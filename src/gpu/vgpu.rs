//! Software-mediated virtual GPU devices.
//!
//! This is TRUEOS's policy and ownership boundary.  Every caller receives a
//! principal-scoped, generation-tagged device with its own GPUVM, resource
//! handles, queues, quotas, and virtual timelines.  Existing kernel render and
//! GPGPU contexts are adopted as privileged devices while retaining their
//! validated LRC/ring/PPGTT layouts.

extern crate alloc;

#[path = "vgpu/emomodel_skin.rs"]
pub(crate) mod emomodel_skin;
#[path = "vgpu/emomodel_live_skin.rs"]
pub(crate) mod emomodel_live_skin;

use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, Ordering};
use spin::Mutex;
use trueos_time::{Duration, Timer};

use super::physical::{
    PhysicalAdapterInfo, PhysicalBufferSlice, PhysicalContextDescriptor, PhysicalContextFaultKind,
    PhysicalContextHandle, PhysicalContextPriority, PhysicalGpuDevice, PhysicalGpuError,
    PhysicalGpuFault, PhysicalGpuVmHandle, PhysicalSchedulerStatus, physical_device,
};

const PAGE_BYTES: usize = 4096;
const CLIENT_GPU_VA_BASE: u64 = 0x1_0000_0000;
const CLIENT_GPU_VA_LIMIT: u64 = 0x0000_7FFF_0000_0000;
pub(crate) const BUFFER_USAGE_MAP_READ: u32 = 1 << 0;
pub(crate) const BUFFER_USAGE_MAP_WRITE: u32 = 1 << 1;
pub(crate) const BUFFER_USAGE_STORAGE: u32 = 1 << 2;
pub(crate) const BUFFER_USAGE_COPY_SRC: u32 = 1 << 3;
pub(crate) const BUFFER_USAGE_COPY_DST: u32 = 1 << 4;
pub(crate) const BUFFER_USAGE_VERTEX: u32 = 1 << 5;
pub(crate) const BUFFER_USAGE_INDEX: u32 = 1 << 6;
pub(crate) const BUFFER_INFO_FLAG_VVIDEO_MEM: u32 = 1 << 0;
const BUFFER_USAGE_ALL: u32 = BUFFER_USAGE_MAP_READ
    | BUFFER_USAGE_MAP_WRITE
    | BUFFER_USAGE_STORAGE
    | BUFFER_USAGE_COPY_SRC
    | BUFFER_USAGE_COPY_DST
    | BUFFER_USAGE_VERTEX
    | BUFFER_USAGE_INDEX;
pub(crate) const SAMPLER_FLAGS_ALL: u32 = 0xF;
pub(crate) const SAMPLER_ADDRESS_U_REPEAT: u32 = 1 << 0;
pub(crate) const SAMPLER_ADDRESS_V_REPEAT: u32 = 1 << 1;

pub(crate) const SHADER_PACKAGE_CLIP_POSITION3_RGBA_FNV1A64: u64 = 0x1438_5963_136A_A36F;
pub(crate) const SHADER_PACKAGE_CLIP_POSITION3_IMMEDIATE_RGBA_FNV1A64: u64 = 0x4A7C_D238_6AA5_C232;
pub(crate) const SHADER_PACKAGE_CLIP_POSITION3_UV_TEXTURE_FNV1A64: u64 = 0xD2A3_B942_FA09_24B6;
const SHADER_PACKAGE_CLIP_POSITION3_RGBA_COLOR: u32 = u32::from_le_bytes([118, 221, 153, 255]);
pub(crate) const MAX_INDEXED_BATCH_DRAWS: usize = crate::intel::render::RESIDENT_SCENE_MAX_DRAWS;

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub(crate) struct Capabilities(u64);

impl Capabilities {
    pub(crate) const BUFFER: Self = Self(1 << 0);
    pub(crate) const QUEUE: Self = Self(1 << 1);
    pub(crate) const TIMELINE: Self = Self(1 << 2);
    pub(crate) const COMPUTE: Self = Self(1 << 3);
    pub(crate) const RENDER: Self = Self(1 << 4);
    pub(crate) const COPY: Self = Self(1 << 5);
    pub(crate) const PRESENT: Self = Self(1 << 6);
    pub(crate) const KERNEL_CONTEXT: Self = Self(1 << 63);
    pub(crate) const CLIENT_BASE: Self =
        Self(Self::BUFFER.0 | Self::QUEUE.0 | Self::TIMELINE.0 | Self::COMPUTE.0 | Self::RENDER.0);

    pub(crate) const fn from_bits(bits: u64) -> Self {
        Self(bits)
    }

    pub(crate) const fn bits(self) -> u64 {
        self.0
    }

    pub(crate) const fn contains(self, required: Self) -> bool {
        self.0 & required.0 == required.0
    }

    const fn intersect(self, allowed: Self) -> Self {
        Self(self.0 & allowed.0)
    }

    const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub(crate) enum KernelClient {
    /// Legacy/default Render carrier. Its identity is permanently bound to
    /// one RCS0 HWLRCA and one PPGTT root on first admission.
    Render,
    /// Additional Render carriers are distinct principals, not aliases for
    /// the legacy Render context. Callers may use them only with independently
    /// allocated LRC/ring/batch/result storage and a distinct PPGTT root.
    Render1,
    Render2,
    /// Ordered compute lane for retained UI producers and general-purpose
    /// synchronous operations. Font Engine work has its own client below.
    GpgpuSystem,
    /// Font Engine lane with its own persistent HWLRCA, ring, PPGTT root, GuC
    /// registration, and exact timeline. Font work must never rewrite or
    /// quarantine the general system-service context.
    GpgpuFont,
    /// Independent compute lane for continuously executing GPU programs. Its
    /// context may remain in flight without blocking system-service compute.
    GpgpuExecution,
    /// Continuously animated Edit background, isolated from synchronous UI
    /// services and a normal-priority peer of Spirit and retained Render.
    GpgpuEditLife,
    /// Bounded reusable block codecs with independent backing and timeline.
    GpgpuCodec,
    /// Fixed-model compute lane with its own persistent PPGTT and GuC context.
    Lfm25,
    /// Persistent UI4 composition queue.  This is deliberately a separate
    /// virtual device/principal from general kernel GPGPU: UI4 may leave one
    /// frame in flight while video conversion and application compute continue
    /// through `GpgpuSystem`, and Font Engine work through `GpgpuFont`.
    Ui4Compositor,
    /// Service-owned GuC BCS0 lane for fast copies, including UI4 staging.
    /// This remains independent of the RCS compositor timeline.
    Vcpy,
}

impl KernelClient {
    pub(crate) const RENDER_CARRIERS: [Self; 3] = [Self::Render, Self::Render1, Self::Render2];

    pub(crate) const fn render_carrier(index: usize) -> Option<Self> {
        match index {
            0 => Some(Self::Render),
            1 => Some(Self::Render1),
            2 => Some(Self::Render2),
            _ => None,
        }
    }

    pub(crate) const fn render_carrier_index(self) -> Option<usize> {
        match self {
            Self::Render => Some(0),
            Self::Render1 => Some(1),
            Self::Render2 => Some(2),
            _ => None,
        }
    }

    pub(crate) const fn name(self) -> &'static str {
        match self {
            Self::Render => "kernel-render-0",
            Self::Render1 => "kernel-render-1",
            Self::Render2 => "kernel-render-2",
            Self::GpgpuSystem => "kernel-gpgpu-system",
            Self::GpgpuFont => "kernel-gpgpu-font",
            Self::GpgpuExecution => "kernel-gpgpu-execution",
            Self::GpgpuEditLife => "kernel-gpgpu-edit-life",
            Self::GpgpuCodec => "kernel-gpgpu-codec",
            Self::Lfm25 => "kernel-lfm25",
            Self::Ui4Compositor => "kernel-ui4-compositor",
            Self::Vcpy => "kernel-vcpy",
        }
    }

    const fn principal(self) -> Principal {
        match self {
            Self::Render => Principal::KernelRender,
            Self::Render1 => Principal::KernelRender1,
            Self::Render2 => Principal::KernelRender2,
            Self::GpgpuSystem => Principal::KernelGpgpuSystem,
            Self::GpgpuFont => Principal::KernelGpgpuFont,
            Self::GpgpuExecution => Principal::KernelGpgpuExecution,
            Self::GpgpuEditLife => Principal::KernelGpgpuEditLife,
            Self::GpgpuCodec => Principal::KernelGpgpuCodec,
            Self::Lfm25 => Principal::KernelLfm25,
            Self::Ui4Compositor => Principal::KernelUi4Compositor,
            Self::Vcpy => Principal::KernelVcpy,
        }
    }

    const fn queue_class(self) -> QueueClass {
        match self {
            Self::Render | Self::Render1 | Self::Render2 => QueueClass::Render,
            Self::GpgpuSystem
            | Self::GpgpuFont
            | Self::GpgpuExecution
            | Self::GpgpuEditLife
            | Self::GpgpuCodec
            | Self::Lfm25 => QueueClass::Compute,
            Self::Ui4Compositor => QueueClass::Compute,
            Self::Vcpy => QueueClass::Copy,
        }
    }

    const fn physical_priority(self) -> PhysicalContextPriority {
        match self {
            // UI4 is the finite downstream scanout combiner. Ordinary
            // composition admits one pending job, so it may preempt producers
            // without manufacturing an unbounded high-priority queue.
            //
            // LFM submissions are likewise bounded interactive batches. A
            // normal-priority context added one repeatable scheduler quantum
            // to every model projection on ADL-S, overwhelming the actual
            // kernel time. Each LFM batch remains bounded to at most three
            // projection walkers, so it cannot turn into a persistent
            // high-priority program.
            // GPGPU system and Font Engine submissions are likewise bounded
            // synchronous kernels. They produce visible retained UI surfaces,
            // so normal priority adds one complete GuC scheduler quantum to
            // every copy/coverage/release stage while UI4 motion remains crisp.
            Self::GpgpuSystem | Self::GpgpuFont | Self::Ui4Compositor | Self::Lfm25 => {
                PhysicalContextPriority::KernelHigh
            }
            // Retained Render carriers, Spirit/Lab256 and Edit animation
            // are independent producers. They can remain continuously
            // runnable even though each request is bounded. Keep them as
            // normal-priority peers so neither side consumer can invert the
            // other, while the downstream compositor can drain a completed
            // frame promptly. The copy service is not scanout-critical.
            Self::Render
            | Self::Render1
            | Self::Render2
            | Self::GpgpuExecution
            | Self::GpgpuEditLife
            | Self::GpgpuCodec
            | Self::Vcpy => PhysicalContextPriority::KernelNormal,
        }
    }

    /// Current physical ABI placement for privileged kernel contexts. ADL-S
    /// exposes RCS0 for render/compute and BCS0 for copies; there is no fake
    /// EU/CCS affinity hidden behind a software carrier number.
    const fn accepts_engine(self, engine: super::physical::PhysicalEngineId) -> bool {
        use super::physical::EngineClass;

        match self {
            Self::Render
            | Self::Render1
            | Self::Render2
            | Self::GpgpuSystem
            | Self::GpgpuFont
            | Self::GpgpuExecution
            | Self::GpgpuEditLife
            | Self::GpgpuCodec
            | Self::Lfm25
            | Self::Ui4Compositor => {
                matches!(engine.class, EngineClass::RenderCompute) && engine.instance == 0
            }
            Self::Vcpy => matches!(engine.class, EngineClass::Copy) && engine.instance == 0,
        }
    }
}

const _: () = {
    assert!(matches!(
        KernelClient::Ui4Compositor.physical_priority(),
        PhysicalContextPriority::KernelHigh
    ));
    assert!(matches!(
        KernelClient::Render.physical_priority(),
        PhysicalContextPriority::KernelNormal
    ));
    assert!(matches!(
        KernelClient::Render1.physical_priority(),
        PhysicalContextPriority::KernelNormal
    ));
    assert!(matches!(
        KernelClient::Render2.physical_priority(),
        PhysicalContextPriority::KernelNormal
    ));
    assert!(matches!(
        KernelClient::GpgpuSystem.physical_priority(),
        PhysicalContextPriority::KernelHigh
    ));
    assert!(matches!(
        KernelClient::GpgpuFont.physical_priority(),
        PhysicalContextPriority::KernelHigh
    ));
    assert!(matches!(
        KernelClient::GpgpuExecution.physical_priority(),
        PhysicalContextPriority::KernelNormal
    ));
    assert!(matches!(KernelClient::Lfm25.physical_priority(), PhysicalContextPriority::KernelHigh));
    assert!(matches!(KernelClient::GpgpuEditLife.physical_priority(), PhysicalContextPriority::KernelNormal));
    assert!(matches!(
        KernelClient::Vcpy.physical_priority(),
        PhysicalContextPriority::KernelNormal
    ));
};

#[cfg(test)]
mod kernel_client_priority_tests {
    use super::{KernelClient, PhysicalContextPriority};

    #[test]
    fn retained_render_and_side_execution_are_peer_producers() {
        for client in KernelClient::RENDER_CARRIERS {
            assert_eq!(
                client.physical_priority(),
                PhysicalContextPriority::KernelNormal,
                "{} must remain a fair producer peer",
                client.name(),
            );
        }
        assert_eq!(
            KernelClient::GpgpuExecution.physical_priority(),
            PhysicalContextPriority::KernelNormal,
        );
    }

    #[test]
    fn ui4_compositor_is_downstream_priority() {
        assert_eq!(
            KernelClient::Ui4Compositor.physical_priority(),
            PhysicalContextPriority::KernelHigh,
        );
    }

    #[test]
    fn copy_service_remains_normal_priority() {
        assert_eq!(KernelClient::Vcpy.physical_priority(), PhysicalContextPriority::KernelNormal,);
    }
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub(crate) enum Principal {
    KernelRender,
    KernelRender1,
    KernelRender2,
    KernelGpgpuSystem,
    KernelGpgpuFont,
    KernelGpgpuExecution,
    KernelGpgpuEditLife,
    KernelGpgpuCodec,
    KernelLfm25,
    KernelUi4Compositor,
    KernelVcpy,
    HostRuntime,
    HullGuest(u16),
    RuntimeTest(u16),
}

impl Principal {
    pub(crate) const fn name(self) -> &'static str {
        match self {
            Self::KernelRender => "kernel-render-0",
            Self::KernelRender1 => "kernel-render-1",
            Self::KernelRender2 => "kernel-render-2",
            Self::KernelGpgpuSystem => "kernel-gpgpu-system",
            Self::KernelGpgpuFont => "kernel-gpgpu-font",
            Self::KernelGpgpuExecution => "kernel-gpgpu-execution",
            Self::KernelGpgpuEditLife => "kernel-gpgpu-edit-life",
            Self::KernelGpgpuCodec => "kernel-gpgpu-codec",
            Self::KernelLfm25 => "kernel-lfm25",
            Self::KernelUi4Compositor => "kernel-ui4-compositor",
            Self::KernelVcpy => "kernel-vcpy",
            Self::HostRuntime => "host-runtime",
            Self::HullGuest(_) => "hull-guest",
            Self::RuntimeTest(_) => "runtime-test",
        }
    }
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub(crate) enum QueueClass {
    Render,
    Compute,
    Copy,
}

impl QueueClass {
    pub(crate) const fn from_raw(raw: u32) -> Option<Self> {
        match raw {
            1 => Some(Self::Render),
            2 => Some(Self::Compute),
            3 => Some(Self::Copy),
            _ => None,
        }
    }

    pub(crate) const fn raw(self) -> u32 {
        match self {
            Self::Render => 1,
            Self::Compute => 2,
            Self::Copy => 3,
        }
    }

    pub(crate) const fn name(self) -> &'static str {
        match self {
            Self::Render => "render",
            Self::Compute => "compute",
            Self::Copy => "copy",
        }
    }

    const fn capability(self) -> Capabilities {
        match self {
            Self::Render => Capabilities::RENDER,
            Self::Compute => Capabilities::COMPUTE,
            Self::Copy => Capabilities::COPY,
        }
    }
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
#[repr(transparent)]
pub(crate) struct DeviceHandle(u64);

impl DeviceHandle {
    pub(crate) const fn from_raw(raw: u64) -> Self {
        Self(raw)
    }

    pub(crate) const fn raw(self) -> u64 {
        self.0
    }
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
#[repr(transparent)]
pub(crate) struct BufferHandle(u64);

impl BufferHandle {
    pub(crate) const fn from_raw(raw: u64) -> Self {
        Self(raw)
    }

    pub(crate) const fn raw(self) -> u64 {
        self.0
    }
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
#[repr(transparent)]
pub(crate) struct SurfaceHandle(u64);

impl SurfaceHandle {
    pub(crate) const fn from_raw(raw: u64) -> Self {
        Self(raw)
    }

    pub(crate) const fn raw(self) -> u64 {
        self.0
    }
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
#[repr(transparent)]
pub(crate) struct ShaderModuleHandle(u64);

impl ShaderModuleHandle {
    pub(crate) const fn from_raw(raw: u64) -> Self {
        Self(raw)
    }
    pub(crate) const fn raw(self) -> u64 {
        self.0
    }
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
#[repr(transparent)]
pub(crate) struct RenderPipelineHandle(u64);

impl RenderPipelineHandle {
    pub(crate) const fn from_raw(raw: u64) -> Self {
        Self(raw)
    }
    pub(crate) const fn raw(self) -> u64 {
        self.0
    }
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
#[repr(transparent)]
pub(crate) struct RetainedMeshHandle(u64);

impl RetainedMeshHandle {
    pub(crate) const fn from_raw(raw: u64) -> Self {
        Self(raw)
    }

    pub(crate) const fn raw(self) -> u64 {
        self.0
    }
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
#[repr(transparent)]
pub(crate) struct RetainedTextureHandle(u64);

impl RetainedTextureHandle {
    pub(crate) const fn from_raw(raw: u64) -> Self {
        Self(raw)
    }

    pub(crate) const fn raw(self) -> u64 {
        self.0
    }
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
#[repr(transparent)]
pub(crate) struct QueueHandle(u64);

impl QueueHandle {
    pub(crate) const fn from_raw(raw: u64) -> Self {
        Self(raw)
    }

    pub(crate) const fn raw(self) -> u64 {
        self.0
    }
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub(crate) struct TimelinePoint {
    pub(crate) queue: QueueHandle,
    pub(crate) value: u64,
    pub(crate) physical_serial: u64,
    pub(crate) physical_publish_sequence: u64,
}

#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct TimelineStatus {
    pub(crate) submitted: u64,
    pub(crate) completed: u64,
    pub(crate) failures: u64,
    pub(crate) last_physical_serial: u64,
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub(crate) struct BufferInfo {
    pub(crate) bytes: usize,
    pub(crate) usage: u32,
    pub(crate) flags: u32,
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub(crate) struct Ui4SurfaceDescriptor {
    pub(crate) window_id: u32,
    pub(crate) phys: u64,
    /// Existing kernel producer address for the retained UI4 allocation. This
    /// is never exposed to the guest; the broker separately maps `phys` into
    /// the tenant GPUVM and uses this address only for mediated execution.
    pub(crate) producer_gpu: u64,
    pub(crate) bytes: usize,
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) pitch: u32,
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub(crate) struct SurfaceInfo {
    pub(crate) handle: SurfaceHandle,
    pub(crate) bytes: usize,
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) pitch: u32,
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub(crate) struct BufferSlice {
    pub(crate) buffer: BufferHandle,
    pub(crate) offset: usize,
    pub(crate) bytes: usize,
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub(crate) struct DeviceInfo {
    pub(crate) capabilities: Capabilities,
    pub(crate) epoch: u64,
    pub(crate) memory_used: usize,
    pub(crate) memory_quota: usize,
    pub(crate) buffer_count: usize,
    pub(crate) queue_count: usize,
    pub(crate) lost: bool,
    pub(crate) adjacency_topology_rendering: bool,
    pub(crate) indexed_msaa2: bool,
    pub(crate) indexed_msaa4: bool,
    pub(crate) emomodel_live_skin: bool,
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub(crate) struct DeviceDiagnostics {
    pub(crate) copied_upload_bytes: u64,
    pub(crate) flushed_vvideo_bytes: u64,
    pub(crate) mapping_digest: u64,
    pub(crate) vvideo_buffers: usize,
    pub(crate) mapping_identity: bool,
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub(crate) enum VgpuError {
    NoPhysicalDevice,
    DeviceNotReady,
    InvalidHandle,
    PermissionDenied,
    DeviceLost,
    Unsupported,
    InvalidSkinInput,
    SkinUnavailable,
    QuotaExceeded,
    OutOfMemory,
    Busy,
    NotComplete,
    Physical(PhysicalGpuError),
}

impl VgpuError {
    pub(crate) const fn name(self) -> &'static str {
        match self {
            Self::NoPhysicalDevice => "no-physical-device",
            Self::DeviceNotReady => "device-not-ready",
            Self::InvalidHandle => "invalid-handle",
            Self::PermissionDenied => "permission-denied",
            Self::DeviceLost => "device-lost",
            Self::Unsupported => "unsupported",
            Self::InvalidSkinInput => "invalid-skin-input",
            Self::SkinUnavailable => "skin-unavailable",
            Self::QuotaExceeded => "quota-exceeded",
            Self::OutOfMemory => "out-of-memory",
            Self::Busy => "busy",
            Self::NotComplete => "not-complete",
            Self::Physical(error) => error.name(),
        }
    }

    pub(crate) const fn errno(self) -> i32 {
        match self {
            Self::NoPhysicalDevice | Self::DeviceNotReady => -19,
            Self::InvalidHandle => -9,
            Self::PermissionDenied => -13,
            Self::DeviceLost => -32,
            Self::Unsupported => -95,
            Self::InvalidSkinInput => -22,
            Self::SkinUnavailable => -61,
            Self::QuotaExceeded | Self::OutOfMemory => -12,
            Self::Busy | Self::NotComplete => -16,
            Self::Physical(_) => -5,
        }
    }
}

impl From<PhysicalGpuError> for VgpuError {
    fn from(error: PhysicalGpuError) -> Self {
        Self::Physical(error)
    }
}

#[derive(Copy, Clone)]
struct Quota {
    memory_bytes: usize,
    buffers: usize,
    queues: usize,
    contexts: usize,
}

impl Quota {
    const KERNEL: Self = Self {
        memory_bytes: usize::MAX,
        buffers: 256,
        queues: 8,
        contexts: 8,
    };
    const HOST: Self = Self {
        memory_bytes: 64 * 1024 * 1024,
        buffers: 128,
        queues: 8,
        contexts: 4,
    };
    const GUEST: Self = Self {
        memory_bytes: 32 * 1024 * 1024,
        // WGPU engines intentionally split persistent scene state across many
        // small buffers.  Keep the byte quota as the isolation boundary, but
        // allow enough opaque handles for a normal Helio scene graph.
        buffers: 256,
        queues: 4,
        contexts: 2,
    };
    // A present-capable guest owns a mapped 1440p UI4 target, a matching D32
    // attachment, upload buffers, and Render0-resident texture copies.  Keep
    // compute-only guests at the smaller isolation boundary while admitting
    // those bounded graphics resources, the complete retained terrain capture,
    // and 2048-class authored mip chains. This is an admission ceiling;
    // terrain storage is allocated to its actual required capacity.
    const GUEST_PRESENT: Self = Self {
        memory_bytes: 512 * 1024 * 1024,
        buffers: 256,
        queues: 4,
        contexts: 2,
    };
    const TEST: Self = Self {
        memory_bytes: 4 * 1024 * 1024,
        buffers: 8,
        queues: 4,
        contexts: 2,
    };
}

enum BufferBacking {
    Dma {
        phys: u64,
        virt: *mut u8,
    },
    GuestPages {
        vm_id: u8,
        guest_va: u64,
        pages: Vec<u64>,
        /// Allocator ownership remains pinned until a definitive PPGTT unmap.
        /// `None` is fail-closed quarantine, never permission to reuse pages.
        dma_pin: Option<crate::allocators::HvGuestDmaPin>,
    },
}

struct SampledBufferCache {
    shape: [u32; 4], // width, height, pitch, sampler flags
    bytes: usize,
    /// This atlas may be updated only while no staged render Arc owns it.
    streaming: bool,
    resident: Arc<crate::intel::render::ResidentSampledTexture>,
}

struct BufferRecord {
    backing: BufferBacking,
    bytes: usize,
    requested_bytes: usize,
    gpu: u64,
    usage: u32,
    epoch: u64,
    in_flight: u32,
    mapping_digest: u64,
    sampled: Option<SampledBufferCache>,
    indexed_atlas: Option<Arc<crate::intel::render::ResidentSampledTexture>>,
    write_revision: u64,
    uploaded_prefix_bytes: usize,
    dirty_ranges: Vec<core::ops::Range<usize>>,
    /// Owner allocation imported into Render0 only for the dedicated shingle
    /// grant. Release requires a definitive unmap after in-flight work retires.
    render_import: Option<crate::intel::render::ResidentRenderBuffer>,
    /// Per-generation Render0 async shingle timeline points (0 = idle).
    shingle_gen_timeline: [u64; 2],
    /// Byte length of each shingle generation when tracked by async submits.
    shingle_gen_bytes: usize,
    /// Render0 async atlas timeline point for an optional V2 atlas buffer
    /// (0 = idle). Cleared only after the owning wave fully retires.
    shingle_atlas_timeline: u64,
}

#[derive(Clone, Copy)]
struct IndexedStreamLease {
    queue: QueueHandle,
    surface: SurfaceHandle,
    atlas: BufferHandle,
}

#[derive(Default)]
struct IndexedStream {
    lease: Option<IndexedStreamLease>,
    mesh: Option<Arc<crate::intel::render::ResidentTriangleMesh>>,
    live_skin: Option<emomodel_live_skin::LiveSkin>,
    quarantined: bool,
}

static INDEXED_STREAM_FLUSHOPT: AtomicBool = AtomicBool::new(false);

pub(crate) fn indexed_stream_flushopt_enabled() -> bool {
    INDEXED_STREAM_FLUSHOPT.load(Ordering::Relaxed)
}

pub(crate) fn set_indexed_stream_flushopt_enabled(enabled: bool) {
    INDEXED_STREAM_FLUSHOPT.store(enabled, Ordering::Relaxed);
}

/// One persistent WGPU pass source. Handle generations and byte offsets are
/// part of the identity; a new source always refreshes the resident payload.
struct VoxyStreamSource {
    vertex_buffer: BufferHandle,
    index_buffer: BufferHandle,
    vertex_offset: usize,
    index_start: usize,
    vertex_revision: u64,
    index_revision: u64,
    validated_vertices: usize,
    indices: Vec<u32>,
    identity_indices: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct VoxyStreamKey {
    vertex_buffer: BufferHandle,
    index_buffer: BufferHandle,
    vertex_offset: usize,
    index_start: usize,
    topology: crate::intel::render::ResidentScenePrimitiveTopology,
}
struct VoxyRetainedStream {
    key: VoxyStreamKey,
    source: Option<VoxyStreamSource>,
    mesh: Arc<crate::intel::render::ResidentTriangleMesh>,
}

struct VoxyStreamUpdate {
    vertices: Vec<(usize, Vec<u8>)>,
    indices: Vec<(usize, Vec<u8>)>,
    camera: [f32; 20],
    vertex_count: usize,
    resident_capacity: usize,
    index_count: u32,
    first_vertex: Option<[f32; 8]>,
}

fn record_dirty_range(
    ranges: &mut Vec<core::ops::Range<usize>>,
    mut range: core::ops::Range<usize>,
) {
    if range.is_empty() {
        return;
    }
    let mut index = 0;
    while index < ranges.len() {
        if range.start <= ranges[index].end && ranges[index].start <= range.end {
            let old = ranges.remove(index);
            range.start = range.start.min(old.start);
            range.end = range.end.max(old.end);
        } else {
            index += 1;
        }
    }
    ranges.push(range);
    ranges.sort_unstable_by_key(|range| range.start);
    // Bound bookkeeping for callers issuing many tiny disjoint writes.
    if ranges.len() > 64 {
        let end = ranges.last().expect("nonempty dirty ranges").end;
        let start = ranges[0].start;
        ranges.clear();
        ranges.push(start..end);
    }
}

unsafe impl Send for BufferRecord {}

struct BufferSlot {
    generation: u32,
    record: Option<BufferRecord>,
}

struct SurfaceRecord {
    window_id: u32,
    phys: u64,
    bytes: usize,
    gpu: u64,
    producer_gpu: u64,
    width: u32,
    height: u32,
    pitch: u32,
    epoch: u64,
    in_flight: u32,
    shingle_retire_timeline: u64,
}

struct SurfaceSlot {
    generation: u32,
    record: Option<SurfaceRecord>,
}

struct ShaderModuleRecord {
    package_digest: u64,
    epoch: u64,
}

struct ShaderModuleSlot {
    generation: u32,
    record: Option<ShaderModuleRecord>,
}

struct RenderPipelineRecord {
    package_digest: u64,
    vertex_stride: u32,
    position_offset: u32,
    epoch: u64,
}

struct RenderPipelineSlot {
    generation: u32,
    record: Option<RenderPipelineRecord>,
}

struct RetainedMeshRecord {
    carrier: crate::intel::render::PicassoCarrierLease,
    resident: Arc<crate::intel::render::ResidentChurnForward>,
    static_geometry: Option<RetainedStaticGeometry>,
    vertex_buffer: BufferHandle,
    index_buffer: BufferHandle,
    double_sided: bool,
    epoch: u64,
    in_flight: u32,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct RetainedStaticDrawKey {
    first_index: u32,
    base_vertex: i32,
}

struct RetainedStaticGeometry {
    vertex_buffer: BufferHandle,
    index_buffer: BufferHandle,
    vertex_offset: u64,
    index_offset: u64,
    vertex_revision: u32,
    draws: Vec<RetainedStaticDrawKey>,
    meshes: Arc<Vec<crate::intel::render::ResidentTriangleMesh>>,
}

struct RetainedMeshSlot {
    generation: u32,
    record: Option<RetainedMeshRecord>,
}

struct RetainedTextureRecord {
    writing: bool,
    carrier: crate::intel::render::PicassoCarrierLease,
    resident: Arc<crate::intel::render::ResidentSampledTexture>,
    width: u32,
    height: u32,
    pitch: u32,
    epoch: u64,
    in_flight: u32,
}

struct RetainedTextureSlot {
    generation: u32,
    record: Option<RetainedTextureRecord>,
}

/// Staged, carrier-pinned members of one `RetainedMaterial` ABI value. The
/// broker resolves every supplied opaque ID before it lets rendering begin, so
/// a frame cannot mix textures from another epoch or Picasso carrier.
struct RetainedMaterialSubmission {
    textures: [Option<Arc<crate::intel::render::ResidentSampledTexture>>;
        v::vgpu::RETAINED_MATERIAL_TEXTURE_COUNT],
    parameters: [u32; 16],
}

impl RetainedMaterialSubmission {
    fn base_color(&self) -> Option<&crate::intel::render::ResidentSampledTexture> {
        self.textures[v::vgpu::RETAINED_MATERIAL_BASE_COLOR].as_deref()
    }
}

/// Validate the public material extension and pack the shader's four vec4s.
/// Presence is derived from authenticated texture handles, never caller flags.
fn pack_retained_material_parameters(
    parameters: &v::vgpu::RetainedMaterialParameters,
    texture_presence: u32,
    double_sided: bool,
) -> Option<[u32; 16]> {
    let unit_interval = |value: f32| value.is_finite() && (0.0..=1.0).contains(&value);
    if parameters.reserved != [0; 3]
        || parameters.flags
            & !(v::vgpu::RETAINED_MATERIAL_FLAG_DOUBLE_SIDED
                | v::vgpu::RETAINED_MATERIAL_FLAG_NEAREST)
            != 0
        || (parameters.flags & v::vgpu::RETAINED_MATERIAL_FLAG_DOUBLE_SIDED != 0) != double_sided
        || texture_presence & !0x1f != 0
        || !parameters
            .base_color_factor
            .iter()
            .copied()
            .all(unit_interval)
        || !parameters
            .emissive_factor
            .iter()
            .copied()
            .all(unit_interval)
        || !parameters.normal_scale.is_finite()
        || !unit_interval(parameters.metallic_factor)
        || !unit_interval(parameters.roughness_factor)
        || !unit_interval(parameters.occlusion_strength)
        || !parameters.alpha_cutoff.is_finite()
        || parameters.alpha_cutoff < 0.0
    {
        return None;
    }
    Some([
        parameters.base_color_factor[0].to_bits(),
        parameters.base_color_factor[1].to_bits(),
        parameters.base_color_factor[2].to_bits(),
        parameters.base_color_factor[3].to_bits(),
        parameters.emissive_factor[0].to_bits(),
        parameters.emissive_factor[1].to_bits(),
        parameters.emissive_factor[2].to_bits(),
        parameters.normal_scale.to_bits(),
        parameters.metallic_factor.to_bits(),
        parameters.roughness_factor.to_bits(),
        parameters.occlusion_strength.to_bits(),
        parameters.alpha_cutoff.to_bits(),
        parameters.flags,
        texture_presence,
        0,
        0,
    ])
}

fn retained_material_contract_accepts(
    sampled: bool,
    pbr: bool,
    material_v2: bool,
    texture_presence: u32,
    legacy_emissive: [f32; 3],
) -> bool {
    if legacy_emissive != [0.0; 3] || texture_presence & !0x1f != 0 {
        return false;
    }
    if pbr {
        sampled && material_v2 && texture_presence & 1 != 0
    } else if material_v2 {
        false
    } else if sampled {
        texture_presence == 1
    } else {
        texture_presence == 0
    }
}

#[cfg(test)]
mod retained_material_parameters_tests {
    use super::{pack_retained_material_parameters, retained_material_contract_accepts};
    use v::vgpu::{RETAINED_MATERIAL_FLAG_DOUBLE_SIDED, RetainedMaterialParameters};

    #[test]
    fn nearest_filter_is_admitted_without_changing_culling_or_map_presence() {
        let p = RetainedMaterialParameters {
            flags: v::vgpu::RETAINED_MATERIAL_FLAG_NEAREST,
            ..RetainedMaterialParameters::default()
        };
        let words = pack_retained_material_parameters(&p, 1, false).unwrap();
        assert_eq!(words[12..], [8, 1, 0, 0]);
        assert!(pack_retained_material_parameters(&p, 1, true).is_none());
    }

    #[test]
    fn packs_factors_and_authenticated_presence_in_shader_vec4_order() {
        let parameters = RetainedMaterialParameters {
            base_color_factor: [0.1, 0.2, 0.3, 0.4],
            emissive_factor: [0.5, 0.6, 0.7],
            normal_scale: -2.0,
            metallic_factor: 0.8,
            roughness_factor: 0.9,
            occlusion_strength: 0.25,
            alpha_cutoff: 0.75,
            flags: RETAINED_MATERIAL_FLAG_DOUBLE_SIDED,
            reserved: [0; 3],
        };
        let words = pack_retained_material_parameters(&parameters, 0x1f, true).unwrap();
        assert_eq!(
            words[..12],
            [
                0.1f32, 0.2, 0.3, 0.4, 0.5, 0.6, 0.7, -2.0, 0.8, 0.9, 0.25, 0.75
            ]
            .map(f32::to_bits)
        );
        assert_eq!(words[12..], [4, 0x1f, 0, 0]);
        let defaults =
            pack_retained_material_parameters(&RetainedMaterialParameters::default(), 1, false)
                .unwrap();
        assert_eq!(
            defaults[..12],
            [
                1.0f32, 1.0, 1.0, 1.0, 0.0, 0.0, 0.0, 1.0, 1.0, 1.0, 1.0, 0.5
            ]
            .map(f32::to_bits)
        );
        assert_eq!(defaults[12..], [0, 1, 0, 0]);
    }

    #[test]
    fn rejects_unimplemented_flags_nonfinite_factors_and_culling_mismatch() {
        let baseline = RetainedMaterialParameters::default();
        for flags in [1, 2, 16, u32::MAX] {
            assert!(
                pack_retained_material_parameters(
                    &RetainedMaterialParameters { flags, ..baseline },
                    1,
                    false
                )
                .is_none()
            );
        }
        assert!(pack_retained_material_parameters(&baseline, 1, true).is_none());
        assert!(pack_retained_material_parameters(&baseline, 0x20, false).is_none());
        for parameters in [
            RetainedMaterialParameters {
                base_color_factor: [f32::NAN; 4],
                ..baseline
            },
            RetainedMaterialParameters {
                emissive_factor: [f32::INFINITY; 3],
                ..baseline
            },
            RetainedMaterialParameters {
                normal_scale: f32::NAN,
                ..baseline
            },
            RetainedMaterialParameters {
                metallic_factor: -0.1,
                ..baseline
            },
            RetainedMaterialParameters {
                roughness_factor: 1.1,
                ..baseline
            },
            RetainedMaterialParameters {
                occlusion_strength: f32::INFINITY,
                ..baseline
            },
            RetainedMaterialParameters {
                alpha_cutoff: -0.1,
                ..baseline
            },
            RetainedMaterialParameters {
                reserved: [1, 0, 0],
                ..baseline
            },
        ] {
            assert!(pack_retained_material_parameters(&parameters, 1, false).is_none());
        }
    }

    #[test]
    fn v1_keeps_its_contract_and_only_v2_pbr_accepts_optional_maps() {
        assert!(retained_material_contract_accepts(false, false, false, 0, [0.0; 3]));
        assert!(retained_material_contract_accepts(true, false, false, 1, [0.0; 3]));
        assert!(!retained_material_contract_accepts(true, false, false, 0x1f, [0.0; 3]));
        assert!(!retained_material_contract_accepts(true, false, true, 1, [0.0; 3]));
        assert!(!retained_material_contract_accepts(true, true, false, 1, [0.0; 3]));
        for presence in 0..32 {
            assert_eq!(
                retained_material_contract_accepts(true, true, true, presence, [0.0; 3]),
                presence & 1 != 0
            );
        }
        assert!(!retained_material_contract_accepts(true, true, true, 0x1f, [1.0; 3]));
    }
}

const MAX_SHINGLE_QUEUE_INFLIGHT: usize = 4;

static PENDING_SHINGLE_BROKER_COUNT: core::sync::atomic::AtomicUsize =
    core::sync::atomic::AtomicUsize::new(0);
static DEFERRED_SHINGLE_TEARDOWN_COUNT: core::sync::atomic::AtomicUsize =
    core::sync::atomic::AtomicUsize::new(0);

#[derive(Copy, Clone, Debug)]
struct PendingShingleSubmission {
    queue_timeline: u64,
    render_timeline: u64,
    release_sequence: u64,
    surface: SurfaceHandle,
    slab_buffer: BufferHandle,
    /// Optional V2 linear RGBA8 atlas retained until the owning wave retires.
    atlas_buffer: Option<BufferHandle>,
    slab_generation: u8,
    /// True once `render_timeline <= pixel_retired` has already advanced the
    /// queue timeline and cleared the slab generation reuse gate. Surface
    /// unmap and queue removal still wait for `wave_retired`.
    pixel_completed: bool,
}

struct QueueRecord {
    class: QueueClass,
    timeline: TimelineStatus,
    failed_points: Vec<u64>,
    /// Broker-visible operation lease. Long synchronous physical calls release
    /// `BROKER`, so queue destruction must remain fenced independently.
    in_flight: u32,
    shingle_pending: Vec<PendingShingleSubmission>,
}

struct QueueSlot {
    generation: u32,
    record: Option<QueueRecord>,
}

struct ContextBinding {
    queue: QueueHandle,
    descriptor: PhysicalContextDescriptor,
    context: PhysicalContextHandle,
}

enum GpuVmBinding {
    Owned(PhysicalGpuVmHandle),
    Borrowed { root_phys: u64 },
}

struct VirtualDevice {
    principal: Principal,
    capabilities: Capabilities,
    quota: Quota,
    epoch: u64,
    lost: bool,
    gpuvm: GpuVmBinding,
    /// First successfully registered privileged context descriptor. Kernel
    /// client identity is a capability for this exact engine, HWLRCA and
    /// PPGTT root; it may never be rebound in-place.
    kernel_context_capability: Option<PhysicalContextDescriptor>,
    next_gpu_va: u64,
    memory_used: usize,
    copied_upload_bytes: u64,
    flushed_vvideo_bytes: u64,
    buffers: Vec<BufferSlot>,
    surfaces: Vec<SurfaceSlot>,
    shader_modules: Vec<ShaderModuleSlot>,
    render_pipelines: Vec<RenderPipelineSlot>,
    retained_meshes: Vec<RetainedMeshSlot>,
    retained_textures: Vec<RetainedTextureSlot>,
    drawable_depths: Vec<(u32, Arc<crate::intel::render::DrawableDepth>)>,
    prepared_raster_arena: Option<crate::intel::render::FixedGlArena>,
    indexed_stream: IndexedStream,
    emomodel_skin: emomodel_skin::Slot,
    /// Each source buffer pair retains its own physical GPU mesh.
    /// Selecting another draw restores its residency and dirty-range history.
    voxy_stream_mesh: Option<Arc<crate::intel::render::ResidentTriangleMesh>>,
    voxy_stream_source: Option<VoxyStreamSource>,
    voxy_stream_key: Option<VoxyStreamKey>,
    voxy_retained_streams: Vec<VoxyRetainedStream>,
    voxy_stream_buffers: Option<(BufferHandle, BufferHandle)>,
    voxy_stream_in_flight: bool,
    voxy_stream_owner: Option<(QueueHandle, SurfaceHandle)>,
    voxy_stream_quarantined: bool,
    /// Phase-1 Picasso carrier. A VMX device may bind one RendererN lane for
    /// its epoch; no retained route may silently select Render0.
    picasso_carrier: Option<crate::intel::render::PicassoCarrierLease>,
    /// Creation holds this broker-visible lease while it drops `BROKER` to
    /// map carrier state.  Close/release must not detach the device during
    /// that staged operation.
    picasso_setup_in_flight: bool,
    /// An ambiguous carrier register/submit/retire is sticky until reboot.
    /// We retain the carrier backing and refuse destructive teardown rather
    /// than releasing pages whose execution ownership is unknown.
    picasso_carrier_quarantined: bool,
    pending_shingle_teardown: bool,
    queues: Vec<QueueSlot>,
    contexts: Vec<ContextBinding>,
}

struct DeviceSlot {
    generation: u32,
    record: Option<VirtualDevice>,
}

struct Broker {
    epoch: u64,
    /// Sticky until a real device reset/reboot. This makes unattributed GuC
    /// faults idempotent and prevents new mediated devices entering a GT whose
    /// ownership can no longer be established.
    physical_lost: bool,
    devices: Vec<DeviceSlot>,
}

static BROKER: Mutex<Broker> = Mutex::new(Broker {
    epoch: 1,
    physical_lost: false,
    devices: Vec::new(),
});

/// Accounting-only view of one broker device.
///
/// Unlike [`broker_status`], producing this record never asks the physical GPU
/// to verify mappings or reads scheduler/adapter state.  It is intended for
/// cheap, best-effort observability of the allocations the vGPU broker itself
/// currently owns.
#[derive(Clone, Debug)]
pub(crate) struct DeviceMemoryAccounting {
    pub(crate) handle: DeviceHandle,
    pub(crate) principal: Principal,
    pub(crate) epoch: u64,
    pub(crate) lost: bool,
    pub(crate) mapped_bytes: usize,
    pub(crate) memory_quota: usize,
    pub(crate) buffer_count: usize,
}

#[derive(Clone, Debug)]
pub(crate) struct BrokerMemoryAccounting {
    pub(crate) epoch: u64,
    pub(crate) total_mapped_bytes: usize,
    pub(crate) total_buffer_count: usize,
    pub(crate) devices: Vec<DeviceMemoryAccounting>,
}

#[derive(Clone, Debug)]
pub(crate) struct DeviceStatusSnapshot {
    pub(crate) handle: DeviceHandle,
    pub(crate) principal: Principal,
    pub(crate) capabilities: Capabilities,
    pub(crate) epoch: u64,
    pub(crate) lost: bool,
    pub(crate) memory_used: usize,
    pub(crate) memory_quota: usize,
    pub(crate) buffers: usize,
    pub(crate) queues: usize,
    pub(crate) contexts: usize,
    pub(crate) kernel_context_capability: Option<PhysicalContextDescriptor>,
    pub(crate) vvideo_buffers: usize,
    pub(crate) vvideo_mapping_identity: bool,
    pub(crate) vvideo_mapping_digest: u64,
    pub(crate) copied_upload_bytes: u64,
    pub(crate) flushed_vvideo_bytes: u64,
}

#[derive(Clone, Debug)]
pub(crate) struct BrokerStatus {
    pub(crate) physical_ready: bool,
    pub(crate) physical_name: &'static str,
    pub(crate) physical_device_id: u16,
    pub(crate) physical_revision_id: u8,
    pub(crate) guc_submission: bool,
    pub(crate) epoch: u64,
    pub(crate) physical_lost: bool,
    pub(crate) scheduler: PhysicalSchedulerStatus,
    pub(crate) kernel_context_boundaries: KernelContextBoundaryStatus,
    pub(crate) devices: Vec<DeviceStatusSnapshot>,
}

#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct KernelContextBoundaryStatus {
    pub(crate) bound: usize,
    pub(crate) active: usize,
    pub(crate) lost_bound: usize,
    pub(crate) coherent: bool,
    pub(crate) unique_hwlrcas: bool,
    pub(crate) unique_ppgtt_roots: bool,
    pub(crate) helio_render_live: bool,
    pub(crate) spirit_execution_live: bool,
    pub(crate) font_engine_live: bool,
    pub(crate) helio_spirit_distinct_hwlrca: bool,
    pub(crate) helio_spirit_distinct_ppgtt_root: bool,
    pub(crate) font_helio_distinct_hwlrca: bool,
    pub(crate) font_helio_distinct_ppgtt_root: bool,
    pub(crate) font_spirit_distinct_hwlrca: bool,
    pub(crate) font_spirit_distinct_ppgtt_root: bool,
}

impl KernelContextBoundaryStatus {
    pub(crate) const fn valid(self) -> bool {
        self.bound != 0
            && self.bound == self.active
            && self.lost_bound == 0
            && self.coherent
            && self.unique_hwlrcas
            && self.unique_ppgtt_roots
    }

    pub(crate) const fn helio_spirit_valid(self) -> bool {
        self.helio_render_live
            && self.spirit_execution_live
            && self.helio_spirit_distinct_hwlrca
            && self.helio_spirit_distinct_ppgtt_root
    }

    pub(crate) const fn font_helio_spirit_valid(self) -> bool {
        self.font_engine_live
            && self.helio_spirit_valid()
            && self.font_helio_distinct_hwlrca
            && self.font_helio_distinct_ppgtt_root
            && self.font_spirit_distinct_hwlrca
            && self.font_spirit_distinct_ppgtt_root
    }
}

#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct BrokerSelfTestReport {
    pub(crate) opened: bool,
    pub(crate) separate_gpuvms: bool,
    pub(crate) buffer_lifecycle: bool,
    pub(crate) cross_principal_rejected: bool,
    pub(crate) quota_rejected: bool,
    pub(crate) timeline_monotonic: bool,
    pub(crate) device_loss_propagated: bool,
    pub(crate) stale_handle_rejected: bool,
    pub(crate) cleanup: bool,
}

impl BrokerSelfTestReport {
    pub(crate) const fn passed(self) -> bool {
        self.opened
            && self.separate_gpuvms
            && self.buffer_lifecycle
            && self.cross_principal_rejected
            && self.quota_rejected
            && self.timeline_monotonic
            && self.device_loss_propagated
            && self.stale_handle_rejected
            && self.cleanup
    }
}

pub(crate) fn open(
    principal: Principal,
    requested: Capabilities,
) -> Result<DeviceHandle, VgpuError> {
    let physical = require_physical()?;
    let allowed = allowed_capabilities(principal, physical);
    let capabilities = requested.intersect(allowed);
    if !capabilities.contains(Capabilities::BUFFER)
        || !capabilities.contains(Capabilities::QUEUE)
        || !capabilities.contains(Capabilities::TIMELINE)
    {
        return Err(VgpuError::PermissionDenied);
    }
    let gpuvm = physical.create_gpuvm()?;
    let mut broker = BROKER.lock();
    if broker.physical_lost {
        // No work was admitted through this VM. Reclaim its CPU-owned page
        // tables instead of publishing a new device after global GT loss.
        drop(broker);
        let _ = physical.destroy_gpuvm(gpuvm);
        return Err(VgpuError::DeviceLost);
    }
    let epoch = broker.epoch;
    let record = VirtualDevice {
        principal,
        capabilities,
        quota: quota_for_device(principal, capabilities),
        epoch,
        lost: false,
        gpuvm: GpuVmBinding::Owned(gpuvm),
        kernel_context_capability: None,
        next_gpu_va: CLIENT_GPU_VA_BASE,
        memory_used: 0,
        copied_upload_bytes: 0,
        flushed_vvideo_bytes: 0,
        buffers: Vec::new(),
        surfaces: Vec::new(),
        shader_modules: Vec::new(),
        render_pipelines: Vec::new(),
        retained_meshes: Vec::new(),
        retained_textures: Vec::new(),
        drawable_depths: Vec::new(),
        prepared_raster_arena: None,
        indexed_stream: IndexedStream::default(),
        emomodel_skin: emomodel_skin::Slot::default(),
        voxy_stream_mesh: None,
        voxy_stream_source: None,
        voxy_stream_key: None,
        voxy_retained_streams: Vec::new(),
        voxy_stream_buffers: None,
        voxy_stream_in_flight: false,
        voxy_stream_owner: None,
        voxy_stream_quarantined: false,
        picasso_carrier: None,
        picasso_setup_in_flight: false,
        picasso_carrier_quarantined: false,
        pending_shingle_teardown: false,
        queues: Vec::new(),
        contexts: Vec::new(),
    };
    Ok(insert_device(&mut broker, record))
}

pub(crate) fn close(principal: Principal, handle: DeviceHandle) -> Result<(), VgpuError> {
    reconcile_shingle_completions();
    let physical = require_physical()?;
    let mut broker = BROKER.lock();
    let device = lookup_device(&broker, handle, principal)?;
    if device_has_operation_leases(device) {
        if device_has_only_pending_shingle_leases(device)
            && !device.lost
            && !crate::intel::render::shingle_async_is_quarantined()
        {
            let device = lookup_device_mut(&mut broker, handle, principal)?;
            device.pending_shingle_teardown = true;
            DEFERRED_SHINGLE_TEARDOWN_COUNT.fetch_add(1, Ordering::AcqRel);
            return Ok(());
        }
        // A known in-flight operation owns its queue and pages. An
        // administrative close attempt is not device loss and must not poison
        // the operation's eventual exact lease release.
        return Err(VgpuError::Busy);
    }
    let mut fault_service = PhysicalFaultServiceResult::default();
    let contexts = destroy_device_contexts_locked(
        &mut broker,
        physical,
        handle,
        principal,
        &mut fault_service,
    );
    let detached = match contexts {
        Ok(_) => match decode_handle(handle.raw()) {
            Err(error) => Err(error),
            Ok((slot, generation)) => broker
                .devices
                .get_mut(slot)
                .filter(|entry| entry.generation == generation)
                .and_then(|entry| entry.record.take())
                .ok_or(VgpuError::InvalidHandle),
        },
        Err(error) => {
            if let Ok(device) = lookup_device_mut(&mut broker, handle, principal) {
                device.lost = true;
            }
            Err(error)
        }
    };
    drop(broker);
    finish_physical_gpu_fault_service(fault_service);
    let mut device = detached?;
    // Renderer release changes carrier PPGTT mappings and must never run
    // beneath BROKER.  The slot stays empty while this detached generation is
    // being torn down, so no replacement device can inherit its resources.
    let result = destroy_device_resources(physical, &mut device);
    if let Err(error) = result {
        let mut broker = BROKER.lock();
        if let Ok((slot, generation)) = decode_handle(handle.raw())
            && let Some(entry) = broker.devices.get_mut(slot)
            && entry.generation == generation
            && entry.record.is_none()
        {
            if error != VgpuError::Busy {
                device.lost = true;
            }
            entry.record = Some(device);
        }
        return Err(error);
    }
    Ok(())
}

/// Tear down every vGPU device owned by a Hull VM at its VMX lifetime
/// boundary. A subsequent occupant of the same VM slot receives fresh handle
/// generations and a new broker epoch. Resources whose GPU ownership is
/// uncertain remain installed, lost, and pinned rather than being reused.
pub(crate) fn release_hull_guest(vm_id: u8) -> (usize, usize, u64) {
    let principal = Principal::HullGuest(vm_id as u16);
    reconcile_shingle_completions();
    // Drain in-flight async shingle work for this VM boundedly before tearing
    // down its devices so clean shutdown does not leave guest storage pinned.
    const SHINGLE_TEARDOWN_TIMEOUT_NS: u64 = 200_000_000;
    let wait_started = crate::chronos::monotonic_nanos();
    while !crate::intel::render::shingle_async_is_quarantined() {
        let has_pending_shingle = {
            let broker = BROKER.lock();
            broker
                .devices
                .iter()
                .filter_map(|slot| slot.record.as_ref())
                .filter(|device| device.principal == principal)
                .any(device_has_pending_shingle_leases)
        };
        if !has_pending_shingle {
            break;
        }
        if crate::chronos::monotonic_nanos().saturating_sub(wait_started)
            >= SHINGLE_TEARDOWN_TIMEOUT_NS
        {
            break;
        }
        reconcile_shingle_completions();
        core::hint::spin_loop();
    }
    let Some(physical) = physical_device().filter(|device| device.ready()) else {
        let broker = BROKER.lock();
        let quarantined = broker
            .devices
            .iter()
            .filter_map(|slot| slot.record.as_ref())
            .filter(|device| device.principal == principal)
            .count();
        return (0, quarantined, broker.epoch);
    };
    let mut broker = BROKER.lock();
    broker.epoch = broker.epoch.wrapping_add(1).max(1);
    let mut released = 0usize;
    let mut quarantined = 0usize;
    let handles: Vec<DeviceHandle> = broker
        .devices
        .iter()
        .enumerate()
        .filter_map(|(slot, entry)| {
            entry
                .record
                .as_ref()
                .filter(|device| device.principal == principal)
                .map(|_| DeviceHandle::from_raw(encode_handle(slot, entry.generation)))
        })
        .collect();
    let mut fault_service = PhysicalFaultServiceResult::default();
    let mut detached = Vec::new();
    for handle in handles {
        if lookup_device(&broker, handle, principal).is_ok_and(device_has_operation_leases) {
            if let Ok(device) = lookup_device_mut(&mut broker, handle, principal)
                && device_has_only_pending_shingle_leases(device)
                && !device.pending_shingle_teardown
                && !crate::intel::render::shingle_async_is_quarantined()
            {
                device.pending_shingle_teardown = true;
                DEFERRED_SHINGLE_TEARDOWN_COUNT.fetch_add(1, Ordering::AcqRel);
            }
            // The VM CPU is gone, but a physical operation still has an exact
            // completion owner. Keep the device live long enough for that
            // completion to release its leases; the VM slot/heap gate below
            // prevents a new tenant from reusing the pages meanwhile.
            quarantined = quarantined.saturating_add(1);
            continue;
        }
        let contexts = destroy_device_contexts_locked(
            &mut broker,
            physical,
            handle,
            principal,
            &mut fault_service,
        );
        if contexts.is_err() {
            let current_epoch = broker.epoch;
            if let Ok(device) = lookup_device_mut(&mut broker, handle, principal) {
                device.epoch = current_epoch;
                device.lost = true;
            }
            quarantined = quarantined.saturating_add(1);
            continue;
        }
        let Ok((slot, generation)) = decode_handle(handle.raw()) else {
            quarantined = quarantined.saturating_add(1);
            continue;
        };
        let current_epoch = broker.epoch;
        let Some(device_slot) = broker.devices.get_mut(slot) else {
            quarantined = quarantined.saturating_add(1);
            continue;
        };
        if device_slot.generation != generation {
            quarantined = quarantined.saturating_add(1);
            continue;
        }
        let Some(device) = device_slot.record.take() else {
            quarantined = quarantined.saturating_add(1);
            continue;
        };
        detached.push((slot, generation, current_epoch, device));
    }
    let epoch = broker.epoch;
    drop(broker);
    finish_physical_gpu_fault_service(fault_service);
    for (slot, generation, current_epoch, mut device) in detached {
        // Exactly as in `close`, all carrier mapping/resource teardown runs
        // detached from BROKER.  The empty generation slot prevents a new VMX
        // tenant from inheriting any still-quarantined carrier allocation.
        match destroy_device_resources(physical, &mut device) {
            Ok(()) => released = released.saturating_add(1),
            Err(_) => {
                device.epoch = current_epoch;
                device.lost = true;
                let mut broker = BROKER.lock();
                if let Some(device_slot) = broker
                    .devices
                    .get_mut(slot)
                    .filter(|entry| entry.generation == generation && entry.record.is_none())
                {
                    device_slot.record = Some(device);
                }
                quarantined = quarantined.saturating_add(1);
            }
        }
    }
    (released, quarantined, epoch)
}

pub(crate) fn device_info(
    principal: Principal,
    handle: DeviceHandle,
) -> Result<DeviceInfo, VgpuError> {
    let adapter = physical_device().map(|physical| physical.adapter_info());
    let adjacency_topology_rendering = adapter.is_some_and(|adapter| {
        crate::intel::render::device_supports_adjacency_geometry_shader(
            adapter.device_id,
            adapter.revision_id,
        )
    });
    let indexed_msaa2 =
        adapter.is_some_and(|adapter| ui4_indexed_msaa_target_supported(adapter, 640, 560, 2));
    let indexed_msaa4 =
        adapter.is_some_and(|adapter| ui4_indexed_msaa_target_supported(adapter, 640, 560, 4));
    let broker = BROKER.lock();
    let device = lookup_device(&broker, handle, principal)?;
    Ok(DeviceInfo {
        capabilities: device.capabilities,
        epoch: device.epoch,
        memory_used: device.memory_used,
        memory_quota: device.quota.memory_bytes,
        buffer_count: device
            .buffers
            .iter()
            .filter(|slot| slot.record.is_some())
            .count(),
        queue_count: device
            .queues
            .iter()
            .filter(|slot| slot.record.is_some())
            .count(),
        lost: device.lost,
        adjacency_topology_rendering,
        indexed_msaa2,
        indexed_msaa4,
        emomodel_live_skin: !device.lost
            && device.capabilities.contains(Capabilities::RENDER)
            && device.capabilities.contains(Capabilities::PRESENT)
            && adapter.is_some_and(emomodel_live_skin::adapter_supported),
    })
}

pub(crate) fn device_diagnostics(
    principal: Principal,
    handle: DeviceHandle,
) -> Result<DeviceDiagnostics, VgpuError> {
    let physical = require_physical()?;
    let broker = BROKER.lock();
    let device = lookup_device(&broker, handle, principal)?;
    ensure_live(device)?;
    let vm = match device.gpuvm {
        GpuVmBinding::Owned(vm) => vm,
        GpuVmBinding::Borrowed { .. } => return Err(VgpuError::Unsupported),
    };
    let mut mapping_digest = 0u64;
    let mut vvideo_buffers = 0usize;
    let mut mapping_identity = true;
    for record in device
        .buffers
        .iter()
        .filter_map(|slot| slot.record.as_ref())
    {
        let BufferBacking::GuestPages { pages, .. } = &record.backing else {
            continue;
        };
        vvideo_buffers = vvideo_buffers.saturating_add(1);
        mapping_digest ^= record
            .mapping_digest
            .rotate_left((vvideo_buffers & 63) as u32);
        mapping_identity &= physical.verify_gpuvm_pages(vm, record.gpu, pages)?;
    }
    Ok(DeviceDiagnostics {
        copied_upload_bytes: device.copied_upload_bytes,
        flushed_vvideo_bytes: device.flushed_vvideo_bytes,
        mapping_digest,
        vvideo_buffers,
        mapping_identity,
    })
}

pub(crate) fn create_buffer(
    principal: Principal,
    device_handle: DeviceHandle,
    bytes: usize,
    usage: u32,
) -> Result<BufferHandle, VgpuError> {
    if bytes == 0 {
        return Err(VgpuError::Unsupported);
    }
    let physical = require_physical()?;
    let alloc_bytes = align_up(bytes, PAGE_BYTES).ok_or(VgpuError::OutOfMemory)?;
    let mut broker = BROKER.lock();
    let device = lookup_device_mut(&mut broker, device_handle, principal)?;
    ensure_live(device)?;
    if !device.capabilities.contains(Capabilities::BUFFER) {
        return Err(VgpuError::PermissionDenied);
    }
    let buffer_count = device
        .buffers
        .iter()
        .filter(|slot| slot.record.is_some())
        .count();
    if buffer_count >= device.quota.buffers
        || device.memory_used.saturating_add(alloc_bytes) > device.quota.memory_bytes
    {
        return Err(VgpuError::QuotaExceeded);
    }
    let gpu = align_up_u64(device.next_gpu_va, PAGE_BYTES as u64).ok_or(VgpuError::OutOfMemory)?;
    let next = gpu
        .checked_add(alloc_bytes as u64)
        .ok_or(VgpuError::OutOfMemory)?;
    if next > CLIENT_GPU_VA_LIMIT {
        return Err(VgpuError::QuotaExceeded);
    }
    // This storage is consumed through the device's PPGTT, so it does not
    // require the generic below-4-GiB DMA aperture. Keeping retained mesh
    // buffers in that constrained pool makes otherwise independent VMX
    // render domains contend with display/media allocations.
    let Some((phys, virt)) = crate::dma::alloc_ppgtt(alloc_bytes, PAGE_BYTES) else {
        return Err(VgpuError::OutOfMemory);
    };
    unsafe {
        core::ptr::write_bytes(virt, 0, alloc_bytes);
    }
    crate::intel::dma_flush(virt, alloc_bytes);
    let vm = match device.gpuvm {
        GpuVmBinding::Owned(vm) => vm,
        GpuVmBinding::Borrowed { .. } => {
            crate::dma::dealloc(virt, alloc_bytes);
            return Err(VgpuError::Unsupported);
        }
    };
    if let Err(error) = physical.map_gpuvm(vm, gpu, phys, alloc_bytes) {
        crate::dma::dealloc(virt, alloc_bytes);
        return Err(error.into());
    }
    device.next_gpu_va = next;
    device.memory_used = device.memory_used.saturating_add(alloc_bytes);
    Ok(insert_buffer(
        device,
        BufferRecord {
            backing: BufferBacking::Dma { phys, virt },
            bytes: alloc_bytes,
            requested_bytes: bytes,
            gpu,
            usage,
            epoch: device.epoch,
            in_flight: 0,
            mapping_digest: 0,
            sampled: None,
            indexed_atlas: None,
            write_revision: 0,
            uploaded_prefix_bytes: 0,
            dirty_ranges: Vec::new(),
            render_import: None,
            shingle_gen_timeline: [0; 2],
            shingle_gen_bytes: 0,
            shingle_atlas_timeline: 0,
        },
    ))
}

/// Register page-granular storage already owned by a Hull guest as
/// vVideoMem. The CPU mapping stays in the guest while the same physical
/// pages become one contiguous virtual range in that guest's PPGTT.
pub(crate) fn create_vvideo_mem(
    principal: Principal,
    device_handle: DeviceHandle,
    guest_va: u64,
    bytes: usize,
    usage: u32,
) -> Result<BufferHandle, VgpuError> {
    let Principal::HullGuest(raw_vm_id) = principal else {
        return Err(VgpuError::PermissionDenied);
    };
    let vm_id = u8::try_from(raw_vm_id).map_err(|_| VgpuError::PermissionDenied)?;
    if bytes == 0
        || guest_va & (PAGE_BYTES as u64 - 1) != 0
        || bytes & (PAGE_BYTES - 1) != 0
        || usage & !BUFFER_USAGE_ALL != 0
        || usage & (BUFFER_USAGE_MAP_READ | BUFFER_USAGE_MAP_WRITE | BUFFER_USAGE_STORAGE) == 0
    {
        return Err(VgpuError::Unsupported);
    }
    // Pin the allocator allocation before resolving or publishing any PPGTT
    // mapping. This closes the raw-ABI path where the guest could otherwise
    // return these pages to its free list while the GPU still named them.
    let dma_pin = crate::allocators::pin_hv_guest_dma_range(vm_id, guest_va, bytes)
        .ok_or(VgpuError::PermissionDenied)?;
    let page_count = bytes / PAGE_BYTES;
    let mut pages = Vec::with_capacity(page_count);
    for page in 0..page_count {
        let gva = guest_va
            .checked_add((page * PAGE_BYTES) as u64)
            .ok_or(VgpuError::Unsupported)?;
        let phys = crate::hv::memory::guest_heap_page_phys_for_vm(vm_id, gva)
            .ok_or(VgpuError::PermissionDenied)?;
        pages.push(phys);
    }

    let physical = require_physical()?;
    let mut broker = BROKER.lock();
    let device = lookup_device_mut(&mut broker, device_handle, principal)?;
    ensure_live(device)?;
    if !device.capabilities.contains(Capabilities::BUFFER) {
        return Err(VgpuError::PermissionDenied);
    }
    if device
        .buffers
        .iter()
        .filter_map(|slot| slot.record.as_ref())
        .any(|record| match &record.backing {
            BufferBacking::GuestPages {
                guest_va: existing, ..
            } => ranges_overlap(*existing, record.bytes, guest_va, bytes),
            BufferBacking::Dma { .. } => false,
        })
    {
        return Err(VgpuError::Busy);
    }
    let buffer_count = device
        .buffers
        .iter()
        .filter(|slot| slot.record.is_some())
        .count();
    if buffer_count >= device.quota.buffers
        || device.memory_used.saturating_add(bytes) > device.quota.memory_bytes
    {
        return Err(VgpuError::QuotaExceeded);
    }
    let gpu = align_up_u64(device.next_gpu_va, PAGE_BYTES as u64).ok_or(VgpuError::OutOfMemory)?;
    let next = gpu
        .checked_add(bytes as u64)
        .ok_or(VgpuError::OutOfMemory)?;
    if next > CLIENT_GPU_VA_LIMIT {
        return Err(VgpuError::QuotaExceeded);
    }
    let vm = match device.gpuvm {
        GpuVmBinding::Owned(vm) => vm,
        GpuVmBinding::Borrowed { .. } => return Err(VgpuError::Unsupported),
    };
    let mut mapped = 0usize;
    for (page, phys) in pages.iter().copied().enumerate() {
        let page_gpu = gpu + (page * PAGE_BYTES) as u64;
        if let Err(error) = physical.map_gpuvm(vm, page_gpu, phys, PAGE_BYTES) {
            // `map_gpuvm` may fail during post-write verification, so include
            // the just-attempted page in rollback rather than assuming an
            // error proves that no PTE was installed.
            let rollback_bytes = mapped.saturating_add(1).saturating_mul(PAGE_BYTES);
            if physical.unmap_gpuvm(vm, gpu, rollback_bytes).is_err() {
                // Rollback did not prove that the partial PPGTT mapping is
                // gone. Keep the allocation pin and fence the whole vGPU/VM
                // lifecycle rather than hand late-write pages back to either
                // allocator or a future VM-slot occupant.
                device.lost = true;
                dma_pin.quarantine();
            }
            return Err(error.into());
        }
        mapped += 1;
    }
    match physical.verify_gpuvm_pages(vm, gpu, &pages) {
        Ok(true) => {}
        Ok(false) => {
            if physical.unmap_gpuvm(vm, gpu, bytes).is_err() {
                device.lost = true;
                dma_pin.quarantine();
            }
            return Err(VgpuError::Physical(PhysicalGpuError::MapFailed));
        }
        Err(error) => {
            if physical.unmap_gpuvm(vm, gpu, bytes).is_err() {
                device.lost = true;
                dma_pin.quarantine();
            }
            return Err(error.into());
        }
    }
    let mapping_digest = vvideo_mapping_digest(device.epoch, guest_va, gpu, pages.len());
    device.next_gpu_va = next;
    device.memory_used = device.memory_used.saturating_add(bytes);
    Ok(insert_buffer(
        device,
        BufferRecord {
            backing: BufferBacking::GuestPages {
                vm_id,
                guest_va,
                pages,
                dma_pin: Some(dma_pin.retain_for_mapping()),
            },
            bytes,
            requested_bytes: bytes,
            gpu,
            usage,
            epoch: device.epoch,
            in_flight: 0,
            mapping_digest,
            sampled: None,
            indexed_atlas: None,
            write_revision: 0,
            uploaded_prefix_bytes: 0,
            dirty_ranges: Vec::new(),
            render_import: None,
            shingle_gen_timeline: [0; 2],
            shingle_gen_bytes: 0,
            shingle_atlas_timeline: 0,
        },
    ))
}

pub(crate) fn flush_vvideo_mem(
    principal: Principal,
    device_handle: DeviceHandle,
    buffer_handle: BufferHandle,
    offset: usize,
    bytes: usize,
) -> Result<usize, VgpuError> {
    cache_maintain_vvideo(
        principal,
        device_handle,
        buffer_handle,
        offset,
        bytes,
        BUFFER_USAGE_MAP_WRITE,
    )
}

pub(crate) fn invalidate_vvideo_mem(
    principal: Principal,
    device_handle: DeviceHandle,
    buffer_handle: BufferHandle,
    offset: usize,
    bytes: usize,
) -> Result<usize, VgpuError> {
    cache_maintain_vvideo(
        principal,
        device_handle,
        buffer_handle,
        offset,
        bytes,
        BUFFER_USAGE_MAP_READ,
    )
}

fn cache_maintain_vvideo(
    principal: Principal,
    device_handle: DeviceHandle,
    buffer_handle: BufferHandle,
    offset: usize,
    bytes: usize,
    required_usage: u32,
) -> Result<usize, VgpuError> {
    let mut broker = BROKER.lock();
    let device = lookup_device_mut(&mut broker, device_handle, principal)?;
    ensure_live(device)?;
    {
        let record = lookup_buffer(device, buffer_handle)?;
        if record.epoch != device.epoch {
            return Err(VgpuError::DeviceLost);
        }
        if record.in_flight != 0 {
            return Err(VgpuError::Busy);
        }
        if record.usage & required_usage == 0 {
            return Err(VgpuError::PermissionDenied);
        }
        let end = offset.checked_add(bytes).ok_or(VgpuError::Unsupported)?;
        if end > record.bytes {
            return Err(VgpuError::Unsupported);
        }
        let BufferBacking::GuestPages { pages, .. } = &record.backing else {
            return Err(VgpuError::Unsupported);
        };
        let mut cursor = offset;
        let mut remaining = bytes;
        while remaining != 0 {
            let page = cursor / PAGE_BYTES;
            let in_page = cursor % PAGE_BYTES;
            let count = core::cmp::min(PAGE_BYTES - in_page, remaining);
            let virt = crate::phys::phys_to_virt(pages[page] as usize) as *mut u8;
            crate::intel::dma_flush(unsafe { virt.add(in_page) }, count);
            cursor += count;
            remaining -= count;
        }
    }
    device.flushed_vvideo_bytes = device.flushed_vvideo_bytes.saturating_add(bytes as u64);
    Ok(bytes)
}

pub(crate) fn buffer_info(
    principal: Principal,
    device_handle: DeviceHandle,
    buffer_handle: BufferHandle,
) -> Result<BufferInfo, VgpuError> {
    let broker = BROKER.lock();
    let device = lookup_device(&broker, device_handle, principal)?;
    ensure_live(device)?;
    let record = lookup_buffer(device, buffer_handle)?;
    Ok(BufferInfo {
        bytes: record.bytes,
        usage: record.usage,
        flags: if matches!(&record.backing, BufferBacking::GuestPages { .. }) {
            BUFFER_INFO_FLAG_VVIDEO_MEM
        } else {
            0
        },
    })
}

pub(crate) fn write_buffer(
    principal: Principal,
    device_handle: DeviceHandle,
    buffer_handle: BufferHandle,
    offset: usize,
    bytes: &[u8],
) -> Result<usize, VgpuError> {
    if PENDING_SHINGLE_BROKER_COUNT.load(Ordering::Acquire) != 0 {
        reconcile_shingle_completions();
    }
    let mut broker = BROKER.lock();
    let device = lookup_device_mut(&mut broker, device_handle, principal)?;
    ensure_live(device)?;
    {
        let record = lookup_buffer_mut(device, buffer_handle)?;
        if record.usage & BUFFER_USAGE_MAP_WRITE == 0 {
            return Err(VgpuError::PermissionDenied);
        }
        if record.in_flight != 0 {
            return Err(VgpuError::Busy);
        }
        let end = offset
            .checked_add(bytes.len())
            .ok_or(VgpuError::Unsupported)?;
        if end > record.bytes {
            return Err(VgpuError::Unsupported);
        }
        if record.shingle_gen_bytes != 0 && !bytes.is_empty() {
            let retired = crate::intel::render::shingle_async_completed_timeline();
            for generation in 0..2 {
                if record.shingle_gen_timeline[generation] > retired {
                    let gen_start = generation * record.shingle_gen_bytes;
                    let gen_end = gen_start + record.shingle_gen_bytes;
                    if offset < gen_end && end > gen_start {
                        return Err(VgpuError::Busy);
                    }
                }
            }
        }
        let virt = match &record.backing {
            BufferBacking::Dma { virt, .. } => *virt,
            BufferBacking::GuestPages { .. } => return Err(VgpuError::Unsupported),
        };
        let released = if bytes.is_empty() {
            0
        } else if let Some(cache) = record.sampled.as_ref().filter(|cache| cache.streaming) {
            update_streaming_sampled_buffer(cache, offset, bytes)?;
            0
        } else {
            release_sampled_buffer(record)?
        };
        if !bytes.is_empty() {
            unsafe {
                core::ptr::copy_nonoverlapping(bytes.as_ptr(), virt.add(offset), bytes.len());
            }
            crate::intel::dma_flush(unsafe { virt.add(offset) }, bytes.len());
            record.write_revision = record.write_revision.wrapping_add(1);
            if offset == 0 || offset == record.uploaded_prefix_bytes {
                record.uploaded_prefix_bytes = end;
            }
            if record.usage & (BUFFER_USAGE_VERTEX | BUFFER_USAGE_INDEX) != 0 {
                record_dirty_range(&mut record.dirty_ranges, offset..end);
            }
        }
        device.memory_used = device.memory_used.saturating_sub(released);
    }
    device.copied_upload_bytes = device
        .copied_upload_bytes
        .saturating_add(bytes.len() as u64);
    Ok(bytes.len())
}

pub(crate) fn read_buffer(
    principal: Principal,
    device_handle: DeviceHandle,
    buffer_handle: BufferHandle,
    offset: usize,
    out: &mut [u8],
) -> Result<usize, VgpuError> {
    let broker = BROKER.lock();
    let device = lookup_device(&broker, device_handle, principal)?;
    ensure_live(device)?;
    let record = lookup_buffer(device, buffer_handle)?;
    if record.usage & BUFFER_USAGE_MAP_READ == 0 {
        return Err(VgpuError::PermissionDenied);
    }
    let end = offset
        .checked_add(out.len())
        .ok_or(VgpuError::Unsupported)?;
    if end > record.bytes {
        return Err(VgpuError::Unsupported);
    }
    let virt = match &record.backing {
        BufferBacking::Dma { virt, .. } => *virt,
        BufferBacking::GuestPages { .. } => return Err(VgpuError::Unsupported),
    };
    if !out.is_empty() {
        crate::intel::dma_flush(unsafe { virt.add(offset) }, out.len());
        unsafe { core::ptr::copy_nonoverlapping(virt.add(offset), out.as_mut_ptr(), out.len()) };
    }
    Ok(out.len())
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn call_flux_flash_attn_f32_v1(
    principal: Principal,
    device_handle: DeviceHandle,
    arena_buffer: BufferHandle,
    q_offset: usize,
    k_offset: usize,
    v_offset: usize,
    out_offset: usize,
    heads: u32,
    seq_len: u32,
    scale: f32,
) -> Result<(), i32> {
    let pages = {
        let mut broker = BROKER.lock();
        let device =
            lookup_device_mut(&mut broker, device_handle, principal).map_err(|e| e.errno())?;
        ensure_live(device).map_err(|e| e.errno())?;
        if !device.capabilities.contains(Capabilities::COMPUTE) {
            return Err(-13);
        }
        let device_epoch = device.epoch;
        let record = lookup_buffer_mut(device, arena_buffer).map_err(|e| e.errno())?;
        if record.epoch != device_epoch {
            return Err(-32);
        }
        if record.in_flight != 0 {
            return Err(-16);
        }
        let required = BUFFER_USAGE_STORAGE | BUFFER_USAGE_MAP_READ | BUFFER_USAGE_MAP_WRITE;
        if record.usage & required != required {
            return Err(-13);
        }
        let BufferBacking::GuestPages { pages, .. } = &record.backing else {
            return Err(-95);
        };
        let pages = pages.clone();
        record.in_flight = record.in_flight.checked_add(1).ok_or(-16)?;
        pages
    };

    let result = crate::intel::gpgpu::dispatch_flux_flash_attn_pages(
        &pages,
        q_offset,
        k_offset,
        v_offset,
        out_offset,
        heads,
        seq_len,
        scale,
    );

    let mut broker = BROKER.lock();
    if let Ok(device) = lookup_device_mut(&mut broker, device_handle, principal) {
        match result {
            Ok(()) | Err(-22) | Err(-19) | Err(-95) | Err(-16) => {
                if let Ok(record) = lookup_buffer_mut(device, arena_buffer) {
                    record.in_flight = record.in_flight.saturating_sub(1);
                }
            }
            // Ambiguous submit (-5) or timeout (-32): leave `in_flight != 0` so
            // `HvGuestDmaPin` stays quarantined fail-closed until reboot.
            Err(_) => {
                device.lost = true;
            }
        }
    }
    result
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn call_flux_q8_matmul_dp4a_v1(
    principal: Principal,
    device_handle: DeviceHandle,
    arena_buffer: BufferHandle,
    tiles_offset: usize,
    lhs_offset: usize,
    out_offset: usize,
    m: u32,
    kb: u32,
    n: u32,
) -> Result<(), i32> {
    let pages = {
        let mut broker = BROKER.lock();
        let device =
            lookup_device_mut(&mut broker, device_handle, principal).map_err(|e| e.errno())?;
        ensure_live(device).map_err(|e| e.errno())?;
        if !device.capabilities.contains(Capabilities::COMPUTE) {
            return Err(-13);
        }
        let device_epoch = device.epoch;
        let record = lookup_buffer_mut(device, arena_buffer).map_err(|e| e.errno())?;
        if record.epoch != device_epoch {
            return Err(-32);
        }
        if record.in_flight != 0 {
            return Err(-16);
        }
        let required = BUFFER_USAGE_STORAGE | BUFFER_USAGE_MAP_READ | BUFFER_USAGE_MAP_WRITE;
        if record.usage & required != required {
            return Err(-13);
        }
        let BufferBacking::GuestPages { pages, .. } = &record.backing else {
            return Err(-95);
        };
        let pages = pages.clone();
        record.in_flight = record.in_flight.checked_add(1).ok_or(-16)?;
        pages
    };

    let result = crate::intel::gpgpu::dispatch_flux_q8_matmul_dp4a_pages(
        &pages,
        tiles_offset,
        lhs_offset,
        out_offset,
        m,
        kb,
        n,
    );

    let mut broker = BROKER.lock();
    if let Ok(device) = lookup_device_mut(&mut broker, device_handle, principal) {
        match result {
            Ok(()) | Err(-22) | Err(-19) | Err(-95) | Err(-16) => {
                if let Ok(record) = lookup_buffer_mut(device, arena_buffer) {
                    record.in_flight = record.in_flight.saturating_sub(1);
                }
            }
            Err(_) => {
                device.lost = true;
            }
        }
    }
    result
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn call_flux_conv3x3_f16_v1(
    principal: Principal,
    device_handle: DeviceHandle,
    arena_buffer: BufferHandle,
    inp_offset: usize,
    weights_offset: usize,
    bias_offset: usize,
    out_offset: usize,
    c_in: u32,
    c_out: u32,
    h: u32,
    w: u32,
    has_bias: u32,
) -> Result<(), i32> {
    let pages = {
        let mut broker = BROKER.lock();
        let device =
            lookup_device_mut(&mut broker, device_handle, principal).map_err(|e| e.errno())?;
        ensure_live(device).map_err(|e| e.errno())?;
        if !device.capabilities.contains(Capabilities::COMPUTE) {
            return Err(-13);
        }
        let device_epoch = device.epoch;
        let record = lookup_buffer_mut(device, arena_buffer).map_err(|e| e.errno())?;
        if record.epoch != device_epoch {
            return Err(-32);
        }
        if record.in_flight != 0 {
            return Err(-16);
        }
        let required = BUFFER_USAGE_STORAGE | BUFFER_USAGE_MAP_READ | BUFFER_USAGE_MAP_WRITE;
        if record.usage & required != required {
            return Err(-13);
        }
        let BufferBacking::GuestPages { pages, .. } = &record.backing else {
            return Err(-95);
        };
        let pages = pages.clone();
        record.in_flight = record.in_flight.checked_add(1).ok_or(-16)?;
        pages
    };

    let result = crate::intel::gpgpu::dispatch_flux_conv3x3_f16_pages(
        &pages,
        inp_offset,
        weights_offset,
        bias_offset,
        out_offset,
        c_in,
        c_out,
        h,
        w,
        has_bias,
    );

    let mut broker = BROKER.lock();
    if let Ok(device) = lookup_device_mut(&mut broker, device_handle, principal) {
        match result {
            Ok(()) | Err(-22) | Err(-19) | Err(-95) | Err(-16) => {
                if let Ok(record) = lookup_buffer_mut(device, arena_buffer) {
                    record.in_flight = record.in_flight.saturating_sub(1);
                }
            }
            Err(_) => {
                device.lost = true;
            }
        }
    }
    result
}

struct InflightFluxBatchOwner {
    principal: Principal,
    device: DeviceHandle,
    arena: BufferHandle,
    seq: u64,
}

static INFLIGHT_FLUX_BATCH_OWNER: Mutex<Option<InflightFluxBatchOwner>> = Mutex::new(None);

pub(crate) fn call_flux_batch_submit_v1(
    principal: Principal,
    device_handle: DeviceHandle,
    arena_buffer: BufferHandle,
    descs: &[v::vgpu::FluxComputeDescV1],
    flags: u32,
) -> Result<u64, i32> {
    let pages = {
        let mut broker = BROKER.lock();
        let device =
            lookup_device_mut(&mut broker, device_handle, principal).map_err(|e| e.errno())?;
        ensure_live(device).map_err(|e| e.errno())?;
        if !device.capabilities.contains(Capabilities::COMPUTE) {
            return Err(-13);
        }
        let device_epoch = device.epoch;
        let record = lookup_buffer_mut(device, arena_buffer).map_err(|e| e.errno())?;
        if record.epoch != device_epoch {
            return Err(-32);
        }
        if record.in_flight != 0 {
            return Err(-16);
        }
        let required = BUFFER_USAGE_STORAGE | BUFFER_USAGE_MAP_READ | BUFFER_USAGE_MAP_WRITE;
        if record.usage & required != required {
            return Err(-13);
        }
        let BufferBacking::GuestPages { pages, .. } = &record.backing else {
            return Err(-95);
        };
        let pages = pages.clone();
        record.in_flight = record.in_flight.checked_add(1).ok_or(-16)?;
        pages
    };

    let result = crate::intel::gpgpu::flux_batch_submit_pages(
        device_handle.raw(),
        &pages,
        descs,
        flags,
    );

    match result {
        Ok(seq) => {
            *INFLIGHT_FLUX_BATCH_OWNER.lock() = Some(InflightFluxBatchOwner {
                principal,
                device: device_handle,
                arena: arena_buffer,
                seq,
            });
            Ok(seq)
        }
        Err(rc) => {
            let mut broker = BROKER.lock();
            if let Ok(device) = lookup_device_mut(&mut broker, device_handle, principal) {
                match rc {
                    -22 | -19 | -95 | -16 => {
                        if let Ok(record) = lookup_buffer_mut(device, arena_buffer) {
                            record.in_flight = record.in_flight.saturating_sub(1);
                        }
                    }
                    _ => {
                        device.lost = true;
                    }
                }
            }
            Err(rc)
        }
    }
}

pub(crate) fn call_flux_batch_poll_v1(
    principal: Principal,
    device_handle: DeviceHandle,
    seq: u64,
    timeout_ms: u32,
) -> Result<u32, i32> {
    let arena_buffer = {
        let guard = INFLIGHT_FLUX_BATCH_OWNER.lock();
        match guard.as_ref() {
            Some(o) if o.principal == principal && o.device == device_handle && o.seq == seq => {
                o.arena
            }
            Some(_) => return Err(-1),
            None => return Err(-22),
        }
    };
    let result = crate::intel::gpgpu::flux_batch_poll(device_handle.raw(), seq, timeout_ms);
    match result {
        Ok(v::vgpu::FLUX_BATCH_STATUS_PENDING) => Ok(v::vgpu::FLUX_BATCH_STATUS_PENDING),
        Ok(status) => {
            *INFLIGHT_FLUX_BATCH_OWNER.lock() = None;
            let mut broker = BROKER.lock();
            if let Ok(device) = lookup_device_mut(&mut broker, device_handle, principal) {
                if let Ok(record) = lookup_buffer_mut(device, arena_buffer) {
                    record.in_flight = record.in_flight.saturating_sub(1);
                }
            }
            Ok(status)
        }
        Err(rc) => {
            if rc != -1 && rc != -22 {
                *INFLIGHT_FLUX_BATCH_OWNER.lock() = None;
                let mut broker = BROKER.lock();
                if let Ok(device) = lookup_device_mut(&mut broker, device_handle, principal) {
                    if let Ok(record) = lookup_buffer_mut(device, arena_buffer) {
                        record.in_flight = record.in_flight.saturating_sub(1);
                    }
                    if rc == -32 {
                        device.lost = true;
                    }
                }
            }
            Err(rc)
        }
    }
}

pub(crate) fn call_native_scalar_f32_v1(
    principal: Principal,
    device_handle: DeviceHandle,
    code_buffer: BufferHandle,
    code_bytes: usize,
    a: u32,
    b: u32,
) -> Result<u32, i32> {
    if code_bytes > super::native_xelp::MAX_CODE_BYTES || code_bytes < 176 {
        return Err(-22);
    }
    let code = {
        let mut broker = BROKER.lock();
        let device =
            lookup_device_mut(&mut broker, device_handle, principal).map_err(|e| e.errno())?;
        ensure_live(device).map_err(|e| e.errno())?;
        if !device.capabilities.contains(Capabilities::COMPUTE) {
            return Err(-13);
        }
        let record = lookup_buffer_mut(device, code_buffer).map_err(|e| e.errno())?;
        if record.usage & BUFFER_USAGE_MAP_READ == 0 || code_bytes > record.bytes {
            return Err(-13);
        }
        let virt = match record.backing {
            BufferBacking::Dma { virt, .. } => virt,
            _ => return Err(-95),
        };
        crate::intel::dma_flush(virt, code_bytes);
        let copy = unsafe { core::slice::from_raw_parts(virt, code_bytes) }.to_vec();
        record.in_flight = record.in_flight.checked_add(1).ok_or(-16)?;
        copy
    };
    let result = crate::intel::gpgpu::native_scalar_f32(&code, a, b);
    let mut broker = BROKER.lock();
    let device = lookup_device_mut(&mut broker, device_handle, principal).map_err(|e| e.errno())?;
    let record = lookup_buffer_mut(device, code_buffer).map_err(|e| e.errno())?;
    // RCS stages its own immutable copy. Even a timed-out request retains no
    // GPU reference to this tenant buffer; the RCS carrier keeps its backing.
    record.in_flight -= 1;
    result
}

pub(crate) fn destroy_buffer(
    principal: Principal,
    device_handle: DeviceHandle,
    buffer_handle: BufferHandle,
) -> Result<(), VgpuError> {
    reconcile_shingle_completions();
    let physical = require_physical()?;
    let mut broker = BROKER.lock();
    let device = lookup_device_mut(&mut broker, device_handle, principal)?;
    ensure_live(device)?;
    if device
        .retained_meshes
        .iter()
        .filter_map(|slot| slot.record.as_ref())
        .any(|mesh| mesh.vertex_buffer == buffer_handle || mesh.index_buffer == buffer_handle)
    {
        return Err(VgpuError::Busy);
    }
    {
        let record = lookup_buffer(device, buffer_handle)?;
        let queued_ref = device
            .queues
            .iter()
            .filter_map(|slot| slot.record.as_ref())
            .flat_map(|queue| queue.shingle_pending.iter())
            .any(|pending| {
                pending.slab_buffer == buffer_handle || pending.atlas_buffer == Some(buffer_handle)
            });
        if record.in_flight != 0
            || record.shingle_gen_timeline.iter().any(|&t| t != 0)
            || record.shingle_atlas_timeline != 0
            || queued_ref
        {
            return Err(VgpuError::Busy);
        }
    }
    if let Some(atlas) = lookup_buffer(device, buffer_handle)?.indexed_atlas.as_ref() {
        if Arc::strong_count(atlas) != 1 {
            return Err(VgpuError::Busy);
        }
        let atlas = Arc::clone(atlas);
        lookup_buffer_mut(device, buffer_handle)?.in_flight = 1;
        drop(broker);
        let released = crate::intel::render::release_resident_sampled_texture(&atlas);
        drop(atlas);
        broker = BROKER.lock();
        let device = lookup_device_mut(&mut broker, device_handle, principal)?;
        let record = lookup_buffer_mut(device, buffer_handle)?;
        record.in_flight = 0;
        if !released {
            device.indexed_stream.quarantined = true;
            device.lost = true;
            return Err(VgpuError::DeviceLost);
        }
        record.indexed_atlas = None;
    }
    let device = lookup_device_mut(&mut broker, device_handle, principal)?;
    ensure_live(device)?;
    release_voxy_retained_buffer(device, buffer_handle)?;
    let (slot, generation) = decode_handle(buffer_handle.raw())?;
    let buffer_slot = device
        .buffers
        .get_mut(slot)
        .ok_or(VgpuError::InvalidHandle)?;
    if buffer_slot.generation != generation {
        return Err(VgpuError::InvalidHandle);
    }
    let record = buffer_slot
        .record
        .as_ref()
        .ok_or(VgpuError::InvalidHandle)?;
    if record.in_flight != 0 {
        return Err(VgpuError::Busy);
    }
    let vm = match device.gpuvm {
        GpuVmBinding::Owned(vm) => vm,
        GpuVmBinding::Borrowed { .. } => return Err(VgpuError::Unsupported),
    };
    let gpu = record.gpu;
    let bytes = record.bytes;
    let released = release_sampled_buffer(buffer_slot.record.as_mut().expect("validated buffer"))?;
    device.memory_used = device.memory_used.saturating_sub(released);
    physical.unmap_gpuvm(vm, gpu, bytes)?;
    let mut record = buffer_slot.record.take().expect("validated vgpu buffer");
    device.memory_used = device.memory_used.saturating_sub(record.bytes);
    let render_import = record.render_import.take();
    drop(broker);
    if let Some(import) = render_import
        && !crate::intel::render::release_resident_render_buffer(&import)
    {
        release_buffer_backing(&mut record);
        return Err(VgpuError::DeviceLost);
    }
    release_buffer_backing(&mut record);
    Ok(())
}

fn retained_mesh_topology(
    topology: u32,
) -> Option<crate::intel::render::ResidentScenePrimitiveTopology> {
    use crate::intel::render::ResidentScenePrimitiveTopology;

    match topology {
        v::vgpu::RETAINED_TOPOLOGY_CUBE_PATCHLIST_1 => {
            Some(ResidentScenePrimitiveTopology::CubePatchList1)
        }
        v::vgpu::RETAINED_TOPOLOGY_BFLY_PATCHLIST_4 => {
            Some(ResidentScenePrimitiveTopology::BflyPatchList4)
        }
        // Zero was the reserved field in the original descriptor ABI, whose
        // only legal retained topology was a triangle list.
        0 | v::vgpu::PRIMITIVE_TOPOLOGY_TRIANGLE_LIST => {
            Some(ResidentScenePrimitiveTopology::TriangleList)
        }
        v::vgpu::PRIMITIVE_TOPOLOGY_POINT_LIST => Some(ResidentScenePrimitiveTopology::PointList),
        v::vgpu::PRIMITIVE_TOPOLOGY_LINE_LIST => Some(ResidentScenePrimitiveTopology::LineList),
        v::vgpu::PRIMITIVE_TOPOLOGY_LINE_LIST_ADJ => {
            Some(ResidentScenePrimitiveTopology::LineListAdj)
        }
        v::vgpu::PRIMITIVE_TOPOLOGY_LINE_LOOP => Some(ResidentScenePrimitiveTopology::LineLoop),
        v::vgpu::PRIMITIVE_TOPOLOGY_LINE_STRIP => Some(ResidentScenePrimitiveTopology::LineStrip),
        v::vgpu::PRIMITIVE_TOPOLOGY_LINE_STRIP_ADJ => {
            Some(ResidentScenePrimitiveTopology::LineStripAdj)
        }
        v::vgpu::PRIMITIVE_TOPOLOGY_TRIANGLE_STRIP => {
            Some(ResidentScenePrimitiveTopology::TriangleStrip)
        }
        v::vgpu::PRIMITIVE_TOPOLOGY_TRIANGLE_LIST_ADJ => {
            Some(ResidentScenePrimitiveTopology::TriangleListAdj)
        }
        v::vgpu::PRIMITIVE_TOPOLOGY_TRIANGLE_STRIP_ADJ => {
            Some(ResidentScenePrimitiveTopology::TriangleStripAdj)
        }
        v::vgpu::PRIMITIVE_TOPOLOGY_TRIANGLE_FAN => {
            Some(ResidentScenePrimitiveTopology::TriangleFan)
        }
        v::vgpu::PRIMITIVE_TOPOLOGY_QUAD_LIST => Some(ResidentScenePrimitiveTopology::QuadList),
        v::vgpu::PRIMITIVE_TOPOLOGY_QUAD_STRIP => Some(ResidentScenePrimitiveTopology::QuadStrip),
        _ => None,
    }
}

#[cfg(test)]
mod retained_mesh_topology_tests {
    use super::retained_mesh_topology;
    use crate::intel::render::ResidentScenePrimitiveTopology;
    use crate::v::vgpu;

    #[test]
    fn accepts_every_retained_native_primitive_mode_and_legacy_triangle_default() {
        let cases = [
            (0, ResidentScenePrimitiveTopology::TriangleList, 3),
            (vgpu::PRIMITIVE_TOPOLOGY_POINT_LIST, ResidentScenePrimitiveTopology::PointList, 1),
            (vgpu::PRIMITIVE_TOPOLOGY_LINE_LIST, ResidentScenePrimitiveTopology::LineList, 2),
            (
                vgpu::PRIMITIVE_TOPOLOGY_LINE_LIST_ADJ,
                ResidentScenePrimitiveTopology::LineListAdj,
                4,
            ),
            (vgpu::PRIMITIVE_TOPOLOGY_LINE_LOOP, ResidentScenePrimitiveTopology::LineLoop, 2),
            (vgpu::PRIMITIVE_TOPOLOGY_LINE_STRIP, ResidentScenePrimitiveTopology::LineStrip, 2),
            (
                vgpu::PRIMITIVE_TOPOLOGY_LINE_STRIP_ADJ,
                ResidentScenePrimitiveTopology::LineStripAdj,
                4,
            ),
            (
                vgpu::PRIMITIVE_TOPOLOGY_TRIANGLE_LIST,
                ResidentScenePrimitiveTopology::TriangleList,
                3,
            ),
            (
                vgpu::PRIMITIVE_TOPOLOGY_TRIANGLE_LIST_ADJ,
                ResidentScenePrimitiveTopology::TriangleListAdj,
                6,
            ),
            (
                vgpu::PRIMITIVE_TOPOLOGY_TRIANGLE_STRIP,
                ResidentScenePrimitiveTopology::TriangleStrip,
                3,
            ),
            (
                vgpu::PRIMITIVE_TOPOLOGY_TRIANGLE_STRIP_ADJ,
                ResidentScenePrimitiveTopology::TriangleStripAdj,
                6,
            ),
            (vgpu::PRIMITIVE_TOPOLOGY_TRIANGLE_FAN, ResidentScenePrimitiveTopology::TriangleFan, 3),
            (vgpu::PRIMITIVE_TOPOLOGY_QUAD_LIST, ResidentScenePrimitiveTopology::QuadList, 4),
            (vgpu::PRIMITIVE_TOPOLOGY_QUAD_STRIP, ResidentScenePrimitiveTopology::QuadStrip, 4),
            (
                vgpu::RETAINED_TOPOLOGY_BFLY_PATCHLIST_4,
                ResidentScenePrimitiveTopology::BflyPatchList4,
                20,
            ),
            (
                vgpu::RETAINED_TOPOLOGY_BFLY_PATCHLIST_4,
                ResidentScenePrimitiveTopology::BflyPatchList4,
                16,
            ),
        ];
        for (wire, expected, valid_count) in cases {
            assert_eq!(retained_mesh_topology(wire), Some(expected));
            assert!(expected.accepts_index_count(valid_count));
        }
        assert_eq!(retained_mesh_topology(u32::MAX), None);
    }
}

pub(crate) fn create_retained_mesh(
    principal: Principal,
    device_handle: DeviceHandle,
    descriptor: v::vgpu::RetainedMeshDescriptor,
) -> Result<RetainedMeshHandle, VgpuError> {
    use crate::intel::render::{BflyHistory, PicassoRetainedShader, ResidentScenePrimitiveTopology};
    use crate::intel::shader::bfly_patches::{
        Geometry, LAYERED_CONTROL_VERTICES, LAYERED_WAKE_CONTROL_VERTICES, projected_mixed_pipeline,
    };

    let double_sided = descriptor.topology & v::vgpu::RETAINED_MESH_FLAG_DOUBLE_SIDED != 0;
    let topology =
        retained_mesh_topology(descriptor.topology & !v::vgpu::RETAINED_MESH_FLAG_DOUBLE_SIDED)
            .ok_or(VgpuError::Unsupported)?;
    if !matches!(
        descriptor.vertex_layout,
        v::vgpu::RETAINED_VERTEX_LAYOUT_POS_NORMAL
            | v::vgpu::RETAINED_VERTEX_LAYOUT_POS_NORMAL_UV
            | v::vgpu::RETAINED_VERTEX_LAYOUT_POS_NORMAL_UV_TANGENT
            | v::vgpu::RETAINED_VERTEX_LAYOUT_POS_NORMAL_UV_TANGENT_INSTANCE_PALETTE
            | v::vgpu::RETAINED_VERTEX_LAYOUT_CUBE_PATCH_SEED
            | v::vgpu::RETAINED_VERTEX_LAYOUT_MAXPIX_TORNADO
            | v::vgpu::RETAINED_VERTEX_LAYOUT_BFLY_PATCHES
            | v::vgpu::RETAINED_VERTEX_LAYOUT_BFLY_OPEN_PATCHES
            | v::vgpu::RETAINED_VERTEX_LAYOUT_BFLY_FLOCK
            | v::vgpu::RETAINED_VERTEX_LAYOUT_BFLY_GROWING_FLOCK
            | v::vgpu::RETAINED_VERTEX_LAYOUT_BFLY_SWAPPING_FLOCK
            | v::vgpu::RETAINED_VERTEX_LAYOUT_BFLY_TRAIL_FLOCK
            | v::vgpu::RETAINED_VERTEX_LAYOUT_BFLY_SMOKE_FLOCK
            | v::vgpu::RETAINED_VERTEX_LAYOUT_BFLY_CLOUD_FLOCK
            | v::vgpu::RETAINED_VERTEX_LAYOUT_BFLY_CLOUD_TRAIL_FLOCK
            | v::vgpu::RETAINED_VERTEX_LAYOUT_BFLY_MIXED_TRAIL_FLOCK
            | v::vgpu::RETAINED_VERTEX_LAYOUT_BFLY_MIXED_SMOKE_FLOCK
            | v::vgpu::RETAINED_VERTEX_LAYOUT_BFLY_MIXED_CLOUD_TRAIL_FLOCK
            | v::vgpu::RETAINED_VERTEX_LAYOUT_BFLY_FILLED_FLOCK
            | v::vgpu::RETAINED_VERTEX_LAYOUT_BFLY_INSET_FILL_FLOCK
            | v::vgpu::RETAINED_VERTEX_LAYOUT_BFLY_OUTLINED_INSET_FLOCK
            | v::vgpu::RETAINED_VERTEX_LAYOUT_BFLY_LAYERED_FLOCK
            | v::vgpu::RETAINED_VERTEX_LAYOUT_BFLY_TWILIGHT_FLOCK
            | v::vgpu::RETAINED_VERTEX_LAYOUT_BFLY_SUNRISE_FLOCK
            | v::vgpu::RETAINED_VERTEX_LAYOUT_BFLY_LAYERED_WAKE_FLOCK
    ) || descriptor.vertex_count == 0
        || !topology.accepts_index_count(descriptor.index_count as usize)
    {
        return Err(VgpuError::Unsupported);
    }
    let shader = match descriptor.vertex_layout {
        v::vgpu::RETAINED_VERTEX_LAYOUT_MAXPIX_TORNADO
            if topology == ResidentScenePrimitiveTopology::PointList =>
        {
            PicassoRetainedShader::MaxpixTornado
        }
        v::vgpu::RETAINED_VERTEX_LAYOUT_BFLY_PATCHES
        | v::vgpu::RETAINED_VERTEX_LAYOUT_BFLY_OPEN_PATCHES
        | v::vgpu::RETAINED_VERTEX_LAYOUT_BFLY_FLOCK
        | v::vgpu::RETAINED_VERTEX_LAYOUT_BFLY_GROWING_FLOCK
        | v::vgpu::RETAINED_VERTEX_LAYOUT_BFLY_SWAPPING_FLOCK
        | v::vgpu::RETAINED_VERTEX_LAYOUT_BFLY_TRAIL_FLOCK
        | v::vgpu::RETAINED_VERTEX_LAYOUT_BFLY_SMOKE_FLOCK
        | v::vgpu::RETAINED_VERTEX_LAYOUT_BFLY_CLOUD_FLOCK
        | v::vgpu::RETAINED_VERTEX_LAYOUT_BFLY_CLOUD_TRAIL_FLOCK
        | v::vgpu::RETAINED_VERTEX_LAYOUT_BFLY_MIXED_TRAIL_FLOCK
        | v::vgpu::RETAINED_VERTEX_LAYOUT_BFLY_MIXED_SMOKE_FLOCK
        | v::vgpu::RETAINED_VERTEX_LAYOUT_BFLY_MIXED_CLOUD_TRAIL_FLOCK
        | v::vgpu::RETAINED_VERTEX_LAYOUT_BFLY_FILLED_FLOCK
        | v::vgpu::RETAINED_VERTEX_LAYOUT_BFLY_INSET_FILL_FLOCK
        | v::vgpu::RETAINED_VERTEX_LAYOUT_BFLY_OUTLINED_INSET_FLOCK
        | v::vgpu::RETAINED_VERTEX_LAYOUT_BFLY_LAYERED_FLOCK
        | v::vgpu::RETAINED_VERTEX_LAYOUT_BFLY_TWILIGHT_FLOCK
        | v::vgpu::RETAINED_VERTEX_LAYOUT_BFLY_SUNRISE_FLOCK
        | v::vgpu::RETAINED_VERTEX_LAYOUT_BFLY_LAYERED_WAKE_FLOCK
            if topology == ResidentScenePrimitiveTopology::BflyPatchList4 && !double_sided =>
        {
            let geometry = match descriptor.vertex_layout {
                v::vgpu::RETAINED_VERTEX_LAYOUT_BFLY_FILLED_FLOCK => Geometry::FilledFlock,
                v::vgpu::RETAINED_VERTEX_LAYOUT_BFLY_TWILIGHT_FLOCK => Geometry::TwilightRibbon,
                v::vgpu::RETAINED_VERTEX_LAYOUT_BFLY_SUNRISE_FLOCK
                | v::vgpu::RETAINED_VERTEX_LAYOUT_BFLY_LAYERED_WAKE_FLOCK => Geometry::SunriseRibbon,
                v::vgpu::RETAINED_VERTEX_LAYOUT_BFLY_INSET_FILL_FLOCK
                | v::vgpu::RETAINED_VERTEX_LAYOUT_BFLY_OUTLINED_INSET_FLOCK
                | v::vgpu::RETAINED_VERTEX_LAYOUT_BFLY_LAYERED_FLOCK => Geometry::InsetFillFlock,
                v::vgpu::RETAINED_VERTEX_LAYOUT_BFLY_MIXED_TRAIL_FLOCK
                | v::vgpu::RETAINED_VERTEX_LAYOUT_BFLY_MIXED_SMOKE_FLOCK
                | v::vgpu::RETAINED_VERTEX_LAYOUT_BFLY_MIXED_CLOUD_TRAIL_FLOCK => {
                    Geometry::MixedFlock
                }
                v::vgpu::RETAINED_VERTEX_LAYOUT_BFLY_SMOKE_FLOCK
                | v::vgpu::RETAINED_VERTEX_LAYOUT_BFLY_CLOUD_FLOCK
                | v::vgpu::RETAINED_VERTEX_LAYOUT_BFLY_CLOUD_TRAIL_FLOCK => Geometry::SmokeFlock,
                v::vgpu::RETAINED_VERTEX_LAYOUT_BFLY_SWAPPING_FLOCK
                | v::vgpu::RETAINED_VERTEX_LAYOUT_BFLY_TRAIL_FLOCK => Geometry::SwappingFlock,
                v::vgpu::RETAINED_VERTEX_LAYOUT_BFLY_GROWING_FLOCK => Geometry::GrowingFlock,
                v::vgpu::RETAINED_VERTEX_LAYOUT_BFLY_FLOCK => Geometry::Flock,
                v::vgpu::RETAINED_VERTEX_LAYOUT_BFLY_OPEN_PATCHES => Geometry::Open,
                _ => Geometry::Closed,
            };
            let layered = descriptor.vertex_layout == v::vgpu::RETAINED_VERTEX_LAYOUT_BFLY_LAYERED_FLOCK;
            let layered_wake =
                descriptor.vertex_layout == v::vgpu::RETAINED_VERTEX_LAYOUT_BFLY_LAYERED_WAKE_FLOCK;
            let count = if layered_wake {
                LAYERED_WAKE_CONTROL_VERTICES
            } else if layered {
                LAYERED_CONTROL_VERTICES
            } else {
                geometry.control_vertices()
            } as u32;
            if descriptor.vertex_count != count || descriptor.index_count != count {
                return Err(VgpuError::Unsupported);
            }
            let adapter = require_physical()?.adapter_info();
            if !crate::intel::shader::bfly_patches_supports_physical_device(
                adapter.vendor_id,
                adapter.device_id,
                adapter.revision_id,
            ) || crate::intel::shader::bfly_patches_pipeline(geometry).is_none()
            {
                return Err(VgpuError::Unsupported);
            }
            let history = match descriptor.vertex_layout {
                v::vgpu::RETAINED_VERTEX_LAYOUT_BFLY_TRAIL_FLOCK
                | v::vgpu::RETAINED_VERTEX_LAYOUT_BFLY_MIXED_TRAIL_FLOCK => {
                    Some(BflyHistory::Monochrome)
                }
                v::vgpu::RETAINED_VERTEX_LAYOUT_BFLY_SMOKE_FLOCK
                | v::vgpu::RETAINED_VERTEX_LAYOUT_BFLY_MIXED_SMOKE_FLOCK => Some(BflyHistory::Smoke),
                v::vgpu::RETAINED_VERTEX_LAYOUT_BFLY_CLOUD_FLOCK => Some(BflyHistory::Cloud),
                v::vgpu::RETAINED_VERTEX_LAYOUT_BFLY_CLOUD_TRAIL_FLOCK
                | v::vgpu::RETAINED_VERTEX_LAYOUT_BFLY_MIXED_CLOUD_TRAIL_FLOCK => {
                    Some(BflyHistory::CloudTrail)
                }
                _ => None,
            };
            if geometry == Geometry::TwilightRibbon {
                if projected_mixed_pipeline().is_none() {
                    return Err(VgpuError::Unsupported);
                }
                PicassoRetainedShader::BflyTwilight
            } else if geometry == Geometry::SunriseRibbon && !layered_wake {
                if crate::intel::shader::bfly_patches_pipeline(Geometry::SunriseOutline).is_none() {
                    return Err(VgpuError::Unsupported);
                }
                PicassoRetainedShader::BflySunrise
            } else if layered_wake
                || layered
                || descriptor.vertex_layout == v::vgpu::RETAINED_VERTEX_LAYOUT_BFLY_OUTLINED_INSET_FLOCK
            {
                if crate::intel::shader::bfly_patches_pipeline(Geometry::InsetOutlineFlock).is_none()
                    || (layered || layered_wake) && projected_mixed_pipeline().is_none()
                    || layered_wake
                        && crate::intel::shader::bfly_patches_pipeline(Geometry::InsetFillFlock).is_none()
                {
                    return Err(VgpuError::Unsupported);
                }
                if layered_wake {
                    PicassoRetainedShader::BflyLayeredWake
                } else if layered {
                    PicassoRetainedShader::BflyLayered
                } else {
                    PicassoRetainedShader::BflyOutlinedInset
                }
            } else if let Some(history) = history {
                if !crate::gpu::app_shaders::present(history.package_id())
                    || (history == BflyHistory::CloudTrail
                        && !crate::gpu::app_shaders::present(BflyHistory::Cloud.package_id()))
                {
                    return Err(VgpuError::Unsupported);
                }
                PicassoRetainedShader::BflyTrail { geometry, history }
            } else {
                PicassoRetainedShader::BflyPatches(geometry)
            }
        }
        v::vgpu::RETAINED_VERTEX_LAYOUT_MAXPIX_TORNADO
        | v::vgpu::RETAINED_VERTEX_LAYOUT_BFLY_PATCHES
        | v::vgpu::RETAINED_VERTEX_LAYOUT_BFLY_OPEN_PATCHES
        | v::vgpu::RETAINED_VERTEX_LAYOUT_BFLY_FLOCK
        | v::vgpu::RETAINED_VERTEX_LAYOUT_BFLY_GROWING_FLOCK
        | v::vgpu::RETAINED_VERTEX_LAYOUT_BFLY_SWAPPING_FLOCK
        | v::vgpu::RETAINED_VERTEX_LAYOUT_BFLY_TRAIL_FLOCK
        | v::vgpu::RETAINED_VERTEX_LAYOUT_BFLY_SMOKE_FLOCK
        | v::vgpu::RETAINED_VERTEX_LAYOUT_BFLY_CLOUD_FLOCK
        | v::vgpu::RETAINED_VERTEX_LAYOUT_BFLY_CLOUD_TRAIL_FLOCK
        | v::vgpu::RETAINED_VERTEX_LAYOUT_BFLY_MIXED_TRAIL_FLOCK
        | v::vgpu::RETAINED_VERTEX_LAYOUT_BFLY_MIXED_SMOKE_FLOCK
        | v::vgpu::RETAINED_VERTEX_LAYOUT_BFLY_MIXED_CLOUD_TRAIL_FLOCK
        | v::vgpu::RETAINED_VERTEX_LAYOUT_BFLY_FILLED_FLOCK
        | v::vgpu::RETAINED_VERTEX_LAYOUT_BFLY_INSET_FILL_FLOCK
        | v::vgpu::RETAINED_VERTEX_LAYOUT_BFLY_OUTLINED_INSET_FLOCK
        | v::vgpu::RETAINED_VERTEX_LAYOUT_BFLY_LAYERED_FLOCK
        | v::vgpu::RETAINED_VERTEX_LAYOUT_BFLY_TWILIGHT_FLOCK
        | v::vgpu::RETAINED_VERTEX_LAYOUT_BFLY_SUNRISE_FLOCK
        | v::vgpu::RETAINED_VERTEX_LAYOUT_BFLY_LAYERED_WAKE_FLOCK => {
            return Err(VgpuError::Unsupported);
        }
        _ if topology == ResidentScenePrimitiveTopology::BflyPatchList4 => {
            return Err(VgpuError::Unsupported);
        }
        _ => PicassoRetainedShader::Standard,
    };
    let vertex_buffer = BufferHandle::from_raw(descriptor.vertex_buffer);
    if (topology == crate::intel::render::ResidentScenePrimitiveTopology::CubePatchList1)
        != (descriptor.vertex_layout == v::vgpu::RETAINED_VERTEX_LAYOUT_CUBE_PATCH_SEED)
    {
        return Err(VgpuError::Unsupported);
    }
    let index_buffer = BufferHandle::from_raw(descriptor.index_buffer);
    let vertex_stride: usize = match descriptor.vertex_layout {
        v::vgpu::RETAINED_VERTEX_LAYOUT_CUBE_PATCH_SEED
        | v::vgpu::RETAINED_VERTEX_LAYOUT_BFLY_PATCHES
        | v::vgpu::RETAINED_VERTEX_LAYOUT_BFLY_OPEN_PATCHES
        | v::vgpu::RETAINED_VERTEX_LAYOUT_BFLY_FLOCK
        | v::vgpu::RETAINED_VERTEX_LAYOUT_BFLY_GROWING_FLOCK
        | v::vgpu::RETAINED_VERTEX_LAYOUT_BFLY_SWAPPING_FLOCK
        | v::vgpu::RETAINED_VERTEX_LAYOUT_BFLY_TRAIL_FLOCK
        | v::vgpu::RETAINED_VERTEX_LAYOUT_BFLY_SMOKE_FLOCK
        | v::vgpu::RETAINED_VERTEX_LAYOUT_BFLY_CLOUD_FLOCK
        | v::vgpu::RETAINED_VERTEX_LAYOUT_BFLY_CLOUD_TRAIL_FLOCK
        | v::vgpu::RETAINED_VERTEX_LAYOUT_BFLY_MIXED_TRAIL_FLOCK
        | v::vgpu::RETAINED_VERTEX_LAYOUT_BFLY_MIXED_SMOKE_FLOCK
        | v::vgpu::RETAINED_VERTEX_LAYOUT_BFLY_MIXED_CLOUD_TRAIL_FLOCK
        | v::vgpu::RETAINED_VERTEX_LAYOUT_BFLY_FILLED_FLOCK
        | v::vgpu::RETAINED_VERTEX_LAYOUT_BFLY_INSET_FILL_FLOCK
        | v::vgpu::RETAINED_VERTEX_LAYOUT_BFLY_OUTLINED_INSET_FLOCK
        | v::vgpu::RETAINED_VERTEX_LAYOUT_BFLY_LAYERED_FLOCK
        | v::vgpu::RETAINED_VERTEX_LAYOUT_BFLY_TWILIGHT_FLOCK
        | v::vgpu::RETAINED_VERTEX_LAYOUT_BFLY_SUNRISE_FLOCK
        | v::vgpu::RETAINED_VERTEX_LAYOUT_BFLY_LAYERED_WAKE_FLOCK => 12,
        v::vgpu::RETAINED_VERTEX_LAYOUT_POS_NORMAL_UV_TANGENT
        | v::vgpu::RETAINED_VERTEX_LAYOUT_POS_NORMAL_UV_TANGENT_INSTANCE_PALETTE => 48,
        v::vgpu::RETAINED_VERTEX_LAYOUT_POS_NORMAL_UV => 32,
        _ => 24,
    };
    let vertex_bytes = (descriptor.vertex_count as usize)
        .checked_mul(vertex_stride)
        .ok_or(VgpuError::Unsupported)?;
    let index_bytes = (descriptor.index_count as usize)
        .checked_mul(4)
        .ok_or(VgpuError::Unsupported)?;
    let vertex_offset =
        usize::try_from(descriptor.vertex_offset).map_err(|_| VgpuError::Unsupported)?;
    let index_offset =
        usize::try_from(descriptor.index_offset).map_err(|_| VgpuError::Unsupported)?;
    // Phase 1: authenticate and copy tenant input while holding BROKER.  The
    // renderer's resident allocation changes its PPGTT and therefore takes
    // RENDER_SUBMIT_RUNTIME; it must never run below this lock (the submit
    // path takes the same locks in the opposite order through the executor).
    let (vertices, mut indices, epoch, gpuvm) = {
        let mut broker = BROKER.lock();
        let device = lookup_device_mut(&mut broker, device_handle, principal)?;
        ensure_live(device)?;
        if !device.capabilities.contains(Capabilities::RENDER)
            || !device.capabilities.contains(Capabilities::COMPUTE)
        {
            return Err(VgpuError::PermissionDenied);
        }
        if device.picasso_setup_in_flight || device.voxy_stream_in_flight {
            return Err(VgpuError::Busy);
        }
        if device.picasso_carrier_quarantined {
            return Err(VgpuError::DeviceLost);
        }
        if device_has_operation_leases(device) {
            return Err(VgpuError::Busy);
        }
        let vertices = {
            let record = lookup_buffer(device, vertex_buffer)?;
            if record.usage & BUFFER_USAGE_VERTEX == 0
                || vertex_offset
                    .checked_add(vertex_bytes)
                    .is_none_or(|end| end > record.bytes)
            {
                return Err(VgpuError::Unsupported);
            }
            let virt = match record.backing {
                BufferBacking::Dma { virt, .. } => virt,
                BufferBacking::GuestPages { .. } => return Err(VgpuError::Unsupported),
            };
            crate::intel::dma_flush(unsafe { virt.add(vertex_offset) }, vertex_bytes);
            unsafe { core::slice::from_raw_parts(virt.add(vertex_offset), vertex_bytes) }.to_vec()
        };
        let indices = {
            let record = lookup_buffer(device, index_buffer)?;
            if record.usage & BUFFER_USAGE_INDEX == 0
                || index_offset
                    .checked_add(index_bytes)
                    .is_none_or(|end| end > record.bytes)
            {
                return Err(VgpuError::Unsupported);
            }
            let virt = match record.backing {
                BufferBacking::Dma { virt, .. } => virt,
                BufferBacking::GuestPages { .. } => return Err(VgpuError::Unsupported),
            };
            crate::intel::dma_flush(unsafe { virt.add(index_offset) }, index_bytes);
            unsafe { core::slice::from_raw_parts(virt.add(index_offset), index_bytes) }
                .chunks_exact(4)
                .map(|bytes| u32::from_le_bytes(bytes.try_into().expect("u32 index")))
                .collect::<Vec<_>>()
        };
        let gpuvm = match device.gpuvm {
            GpuVmBinding::Owned(vm) => vm,
            GpuVmBinding::Borrowed { .. } => return Err(VgpuError::Unsupported),
        };
        // Set this only after every fallible broker-side validation/copy has
        // completed.  From here until publish/rollback, close sees a real
        // operation lease and cannot detach the generation.
        device.picasso_setup_in_flight = true;
        (vertices, indices, device.epoch, gpuvm)
    };

    // Gen12 has no line-loop assembly.  Preserve glTF's source topology in
    // the retained resident, but materialize the final-to-first segment in
    // its immutable renderer-owned draw plan before the first presentation.
    if topology == crate::intel::render::ResidentScenePrimitiveTopology::LineLoop {
        indices.push(*indices.first().ok_or(VgpuError::Unsupported)?);
    }

    // Phase 2: bind one RendererN carrier and allocate/map renderer-owned
    // storage without BROKER held. The only legal root is this VMX device's
    // existing owned GPUVM; pool exhaustion is rejected rather than falling
    // back to Render0.
    let physical = match require_physical() {
        Ok(physical) => physical,
        Err(error) => {
            clear_picasso_setup_lease(principal, device_handle, epoch);
            return Err(error);
        }
    };
    let root_phys = match physical.gpuvm_root_phys(gpuvm) {
        Ok(root_phys) => root_phys,
        Err(error) => {
            clear_picasso_setup_lease(principal, device_handle, epoch);
            return Err(error.into());
        }
    };
    let claim = match crate::intel::render::claim_picasso_render1(
        device_handle.raw(),
        epoch,
        gpuvm,
        root_phys,
    ) {
        Ok(claim) => claim,
        Err(reason) => {
            clear_picasso_setup_lease(principal, device_handle, epoch);
            return Err(match reason {
                "picasso-carrier-capacity" => VgpuError::Busy,
                _ => VgpuError::DeviceLost,
            });
        }
    };
    let carrier = claim.lease();
    if claim.newly_claimed()
        && !crate::intel::render::bind_picasso_render1_warm_ppgtt(carrier, physical)
    {
        rollback_new_picasso_carrier(principal, device_handle, epoch, carrier, physical);
        return Err(VgpuError::DeviceLost);
    }
    let resident = match crate::intel::render::create_resident_picasso_retained_mesh(
        carrier,
        &vertices,
        &indices,
        if descriptor.vertex_layout == v::vgpu::RETAINED_VERTEX_LAYOUT_POS_NORMAL_UV_TANGENT_INSTANCE_PALETTE {
            255
        } else if shader != PicassoRetainedShader::Standard {
            1
        } else {
            v::vgpu::MAX_RETAINED_SCENE_INSTANCES
        },
        vertex_stride as u32,
        double_sided,
        topology,
        shader,
        descriptor.vertex_layout == v::vgpu::RETAINED_VERTEX_LAYOUT_POS_NORMAL_UV_TANGENT_INSTANCE_PALETTE,
    ) {
        Ok(resident) => resident,
        Err(_) => {
            if claim.newly_claimed() {
                rollback_new_picasso_carrier(principal, device_handle, epoch, carrier, physical);
            } else {
                clear_picasso_setup_lease(principal, device_handle, epoch);
            }
            return Err(VgpuError::Unsupported);
        }
    };

    // Phase 3: publish only into the same live device generation and only if
    // both authenticated tenant handles still exist.  If close/destroy won
    // the race, release this unpublished renderer allocation rather than
    // attaching it to a replacement device or handle generation.
    let mut resident = Some(resident);
    let mut broker = BROKER.lock();
    let publish = (|| {
        let device = lookup_device_mut(&mut broker, device_handle, principal)?;
        ensure_live(device)?;
        if device.epoch != epoch
            || !device.picasso_setup_in_flight
            || device.picasso_carrier_quarantined
            || lookup_buffer(device, vertex_buffer).is_err()
            || lookup_buffer(device, index_buffer).is_err()
        {
            return Err(VgpuError::DeviceLost);
        }
        if device
            .picasso_carrier
            .is_some_and(|existing| existing != carrier)
        {
            return Err(VgpuError::DeviceLost);
        }
        device.picasso_carrier = Some(carrier);
        device.picasso_setup_in_flight = false;
        Ok(insert_retained_mesh(
            device,
            RetainedMeshRecord {
                carrier,
                resident: Arc::new(resident.take().expect("unpublished resident allocation")),
                static_geometry: None,
                vertex_buffer,
                index_buffer,
                double_sided,
                epoch,
                in_flight: 0,
            },
        ))
    })();
    if publish.is_err() {
        drop(broker);
        let resident = resident.expect("failed publication retains resident allocation");
        let released = crate::intel::render::release_resident_churn_forward(&resident);
        if !released {
            mark_picasso_carrier_quarantined(principal, device_handle, epoch, carrier);
        } else if claim.newly_claimed() {
            rollback_new_picasso_carrier(principal, device_handle, epoch, carrier, physical);
        } else {
            clear_picasso_setup_lease(principal, device_handle, epoch);
        }
    }
    publish
}

fn clear_picasso_setup_lease(principal: Principal, handle: DeviceHandle, epoch: u64) {
    let mut broker = BROKER.lock();
    if let Ok(device) = lookup_device_mut(&mut broker, handle, principal)
        && device.epoch == epoch
    {
        device.picasso_setup_in_flight = false;
    }
}

/// First-claim rollback never touches an existing device carrier.  If its
/// unsubmitted mapping drain itself is ambiguous, retain the exact lease on
/// the device and make the failure sticky before any close path can release
/// one of its pages.
fn rollback_new_picasso_carrier(
    principal: Principal,
    handle: DeviceHandle,
    epoch: u64,
    carrier: crate::intel::render::PicassoCarrierLease,
    physical: &'static dyn PhysicalGpuDevice,
) {
    if crate::intel::render::teardown_unsubmitted_picasso_render1(carrier, physical) {
        clear_picasso_setup_lease(principal, handle, epoch);
        return;
    }
    mark_picasso_carrier_quarantined(principal, handle, epoch, carrier);
}

fn mark_picasso_carrier_quarantined(
    principal: Principal,
    handle: DeviceHandle,
    epoch: u64,
    carrier: crate::intel::render::PicassoCarrierLease,
) {
    let mut broker = BROKER.lock();
    if let Ok(device) = lookup_device_mut(&mut broker, handle, principal)
        && device.epoch == epoch
    {
        // A first claim has not published yet; attach it solely so close
        // sees the exact quarantined owner and refuses resource release.
        if device.picasso_carrier.is_none() {
            device.picasso_carrier = Some(carrier);
        }
        device.picasso_setup_in_flight = false;
        device.picasso_carrier_quarantined = true;
        device.lost = true;
    }
}

pub(crate) fn destroy_retained_mesh(
    principal: Principal,
    device_handle: DeviceHandle,
    mesh_handle: RetainedMeshHandle,
) -> Result<(), VgpuError> {
    let mut broker = BROKER.lock();
    let device = lookup_device_mut(&mut broker, device_handle, principal)?;
    ensure_live(device)?;
    if device_has_operation_leases(device) {
        return Err(VgpuError::Busy);
    }
    let (slot, generation) = decode_handle(mesh_handle.raw())?;
    let entry = device
        .retained_meshes
        .get_mut(slot)
        .ok_or(VgpuError::InvalidHandle)?;
    if entry.generation != generation {
        return Err(VgpuError::InvalidHandle);
    }
    if entry
        .record
        .as_ref()
        .is_none_or(|record| record.in_flight != 0)
    {
        return Err(VgpuError::Busy);
    }
    let record = entry.record.take().ok_or(VgpuError::InvalidHandle)?;
    // Consume neither Arc until both allocations are exclusively owned.  A
    // partial successful unwrap followed by a Busy return would otherwise
    // lose the static allocation when restoring this record.
    if Arc::strong_count(&record.resident) != 1
        || record
            .static_geometry
            .as_ref()
            .is_some_and(|geometry| Arc::strong_count(&geometry.meshes) != 1)
    {
        entry.record = Some(record);
        return Err(VgpuError::Busy);
    }
    let RetainedMeshRecord {
        resident,
        static_geometry,
        ..
    } = record;
    let static_meshes = if let Some(static_geometry) = static_geometry {
        let meshes = match Arc::try_unwrap(static_geometry.meshes) {
            Ok(meshes) => meshes,
            Err(_) => unreachable!("preflighted static mesh ownership"),
        };
        Some(meshes)
    } else {
        None
    };
    let resident = match Arc::try_unwrap(resident) {
        Ok(resident) => resident,
        Err(_) => unreachable!("preflighted resident ownership"),
    };
    // The record is now detached from this exact device slot and no external
    // Arc can retain either allocation.  Releasing it mutates the renderer
    // PPGTT, so do that after dropping BROKER; otherwise teardown recreates
    // the same BROKER -> RENDER_SUBMIT_RUNTIME inversion as creation.
    drop(broker);
    let mut static_released = true;
    if let Some(meshes) = static_meshes.as_ref() {
        for mesh in meshes {
            static_released &= crate::intel::render::release_resident_triangle_mesh(mesh);
        }
    }
    let resident_released = crate::intel::render::release_resident_churn_forward(&resident);
    if static_released && resident_released {
        Ok(())
    } else {
        // Do not reattach a failed/quarantined renderer allocation to a
        // possibly closed or replacement device generation.  The renderer
        // owns the failed mapping until reset; its vGPU handle is gone.
        Err(VgpuError::DeviceLost)
    }
}

/// Publish one decoded RGBA8 image directly into the device's existing
/// Picasso carrier. The caller supplies kernel-owned decode bytes;
/// the returned handle is generation-checked and never exposes either mapping.
pub(crate) fn create_retained_texture(
    principal: Principal,
    device_handle: DeviceHandle,
    width: u32,
    height: u32,
    pitch: u32,
    bytes: &[u8],
) -> Result<RetainedTextureHandle, VgpuError> {
    const RETAINED_TEXTURE_LIMIT: usize = 128;
    let expected_bytes = usize::try_from(
        u64::from(pitch)
            .checked_mul(u64::from(height))
            .ok_or(VgpuError::Unsupported)?,
    )
    .map_err(|_| VgpuError::Unsupported)?;
    if width == 0
        || height == 0
        || pitch != width.checked_mul(4).ok_or(VgpuError::Unsupported)?
        || expected_bytes != bytes.len()
    {
        return Err(VgpuError::Unsupported);
    }

    let (carrier, epoch) = {
        let mut broker = BROKER.lock();
        let device = lookup_device_mut(&mut broker, device_handle, principal)?;
        ensure_live(device)?;
        if !device.capabilities.contains(Capabilities::RENDER) {
            return Err(VgpuError::PermissionDenied);
        }
        if device.picasso_carrier_quarantined {
            return Err(VgpuError::DeviceLost);
        }
        if device.picasso_setup_in_flight || device_has_operation_leases(device) {
            return Err(VgpuError::Busy);
        }
        if device
            .retained_textures
            .iter()
            .filter(|slot| slot.record.is_some())
            .count()
            >= RETAINED_TEXTURE_LIMIT
        {
            return Err(VgpuError::QuotaExceeded);
        }
        let carrier = device.picasso_carrier.ok_or(VgpuError::InvalidHandle)?;
        device.picasso_setup_in_flight = true;
        (carrier, device.epoch)
    };

    let resident = match crate::intel::render::create_picasso_resident_sampled_rgba8_texture(
        carrier,
        width,
        height,
        pitch,
        SAMPLER_ADDRESS_U_REPEAT | SAMPLER_ADDRESS_V_REPEAT,
        bytes,
    ) {
        Ok(resident) => resident,
        Err(reason) => {
            crate::log_important!(target: "render";
                "vmedia-retained: proof=carrier-publication-failed accepted=0 device=0x{:X} carrier={} width={} height={} stride={} bytes={} reason={}\n",
                device_handle.raw(),
                carrier.carrier().label(),
                width,
                height,
                pitch,
                bytes.len(),
                reason,
            );
            clear_picasso_setup_lease(principal, device_handle, epoch);
            return Err(VgpuError::OutOfMemory);
        }
    };

    let mut resident = Some(resident);
    let mut broker = BROKER.lock();
    let publish = (|| {
        let device = lookup_device_mut(&mut broker, device_handle, principal)?;
        ensure_live(device)?;
        if device.epoch != epoch
            || !device.picasso_setup_in_flight
            || device.picasso_carrier != Some(carrier)
            || device.picasso_carrier_quarantined
        {
            return Err(VgpuError::DeviceLost);
        }
        device.picasso_setup_in_flight = false;
        Ok(insert_retained_texture(
            device,
            RetainedTextureRecord {
                writing: false,
                carrier,
                resident: Arc::new(resident.take().expect("unpublished retained texture")),
                width,
                height,
                pitch,
                epoch,
                in_flight: 0,
            },
        ))
    })();
    if publish.is_err() {
        drop(broker);
        let resident = resident.expect("failed texture publication retains allocation");
        if !crate::intel::render::release_resident_sampled_texture(&resident) {
            mark_picasso_carrier_quarantined(principal, device_handle, epoch, carrier);
        } else {
            clear_picasso_setup_lease(principal, device_handle, epoch);
        }
    }
    publish
}

pub(crate) fn destroy_retained_texture(
    principal: Principal,
    device_handle: DeviceHandle,
    texture_handle: RetainedTextureHandle,
) -> Result<(), VgpuError> {
    let mut broker = BROKER.lock();
    let device = lookup_device_mut(&mut broker, device_handle, principal)?;
    ensure_live(device)?;
    // Unrelated queue/surface work does not own this mapping. Exact draw use
    // is fenced below by the record lease and resident Arc count, which also
    // lets cancellation reclaim a newly published but never submitted image.
    let (slot, generation) = decode_handle(texture_handle.raw())?;
    let entry = device
        .retained_textures
        .get_mut(slot)
        .ok_or(VgpuError::InvalidHandle)?;
    if entry.generation != generation
        || entry.record.as_ref().is_none_or(|record| {
            record.writing || record.in_flight != 0 || Arc::strong_count(&record.resident) != 1
        })
    {
        return Err(VgpuError::Busy);
    }
    let record = entry.record.take().ok_or(VgpuError::InvalidHandle)?;
    let resident = Arc::try_unwrap(record.resident).map_err(|_| VgpuError::Busy)?;
    let carrier = record.carrier;
    let epoch = record.epoch;
    drop(broker);
    if crate::intel::render::release_resident_sampled_texture(&resident) {
        Ok(())
    } else {
        mark_picasso_carrier_quarantined(principal, device_handle, epoch, carrier);
        Err(VgpuError::DeviceLost)
    }
}

/// Engine-side resolver for an opaque texture ID. The `Arc` pins the exact
/// carrier mapping while an authenticated draw is staged; principal, device,
/// generation, epoch, and carrier identity are all revalidated first.
pub(crate) fn resolve_retained_texture(
    principal: Principal,
    device_handle: DeviceHandle,
    texture_handle: RetainedTextureHandle,
) -> Result<Arc<crate::intel::render::ResidentSampledTexture>, VgpuError> {
    let broker = BROKER.lock();
    let device = lookup_device(&broker, device_handle, principal)?;
    ensure_live(device)?;
    let record = lookup_retained_texture(device, texture_handle)?;
    if record.epoch != device.epoch
        || device.picasso_carrier != Some(record.carrier)
        || record.width == 0
        || record.height == 0
        || record.pitch != record.width.saturating_mul(4)
    {
        return Err(VgpuError::DeviceLost);
    }
    if record.writing {
        return Err(VgpuError::Busy);
    }
    Ok(Arc::clone(&record.resident))
}

pub(crate) fn import_ui4_surface(
    principal: Principal,
    device_handle: DeviceHandle,
    descriptor: Ui4SurfaceDescriptor,
) -> Result<SurfaceInfo, VgpuError> {
    reconcile_shingle_completions();
    if descriptor.width == 0
        || descriptor.height == 0
        || descriptor.phys & (PAGE_BYTES as u64 - 1) != 0
        || descriptor.bytes == 0
        || descriptor.bytes & (PAGE_BYTES - 1) != 0
        || descriptor.pitch < descriptor.width.saturating_mul(4)
        || (descriptor.pitch as usize)
            .checked_mul(descriptor.height as usize)
            .is_none_or(|required| required > descriptor.bytes)
    {
        return Err(VgpuError::Unsupported);
    }
    let physical = require_physical()?;
    let mut broker = BROKER.lock();
    if broker
        .devices
        .iter()
        .filter_map(|slot| slot.record.as_ref())
        .flat_map(|device| device.surfaces.iter())
        .filter_map(|slot| slot.record.as_ref())
        .any(|surface| surface.phys == descriptor.phys)
    {
        return Err(VgpuError::Busy);
    }
    let device = lookup_device_mut(&mut broker, device_handle, principal)?;
    ensure_live(device)?;
    if !device.capabilities.contains(Capabilities::PRESENT) {
        return Err(VgpuError::PermissionDenied);
    }
    let resource_count = device
        .buffers
        .iter()
        .filter(|slot| slot.record.is_some())
        .count()
        .saturating_add(
            device
                .surfaces
                .iter()
                .filter(|slot| slot.record.is_some())
                .count(),
        );
    if resource_count >= device.quota.buffers
        || device.memory_used.saturating_add(descriptor.bytes) > device.quota.memory_bytes
    {
        return Err(VgpuError::QuotaExceeded);
    }
    let gpu = align_up_u64(device.next_gpu_va, PAGE_BYTES as u64).ok_or(VgpuError::OutOfMemory)?;
    let next = gpu
        .checked_add(descriptor.bytes as u64)
        .ok_or(VgpuError::OutOfMemory)?;
    if next > CLIENT_GPU_VA_LIMIT {
        return Err(VgpuError::QuotaExceeded);
    }
    let vm = match device.gpuvm {
        GpuVmBinding::Owned(vm) => vm,
        GpuVmBinding::Borrowed { .. } => return Err(VgpuError::Unsupported),
    };
    physical.map_gpuvm(vm, gpu, descriptor.phys, descriptor.bytes)?;
    device.next_gpu_va = next;
    device.memory_used = device.memory_used.saturating_add(descriptor.bytes);
    let handle = insert_surface(
        device,
        SurfaceRecord {
            window_id: descriptor.window_id,
            phys: descriptor.phys,
            bytes: descriptor.bytes,
            gpu,
            producer_gpu: descriptor.producer_gpu,
            width: descriptor.width,
            height: descriptor.height,
            pitch: descriptor.pitch,
            epoch: device.epoch,
            in_flight: 1,
            shingle_retire_timeline: 0,
        },
    );
    Ok(SurfaceInfo {
        handle,
        bytes: descriptor.bytes,
        width: descriptor.width,
        height: descriptor.height,
        pitch: descriptor.pitch,
    })
}

pub(crate) fn create_shader_module(
    principal: Principal,
    device_handle: DeviceHandle,
    package_digest: u64,
) -> Result<ShaderModuleHandle, VgpuError> {
    if package_digest != SHADER_PACKAGE_CLIP_POSITION3_RGBA_FNV1A64
        && package_digest != SHADER_PACKAGE_CLIP_POSITION3_IMMEDIATE_RGBA_FNV1A64
        && package_digest != v::vgpu::SHADER_PACKAGE_WC3_FIXED_FNV1A64
        && package_digest != SHADER_PACKAGE_CLIP_POSITION3_UV_TEXTURE_FNV1A64
        && package_digest != v::vgpu::SHADER_PACKAGE_VOXY_HEADLESS_FNV1A64
        && package_digest != v::vgpu::SHADER_PACKAGE_VOXY_HEADLESS_TEXTURE_FNV1A64
        && package_digest != v::vgpu::SHADER_PACKAGE_VOXY_FIGURE_FNV1A64
        && package_digest != v::vgpu::SHADER_PACKAGE_VOXY_FLAT_CLOUD_FNV1A64
    {
        return Err(VgpuError::Unsupported);
    }
    let app_package = match package_digest {
        v::vgpu::SHADER_PACKAGE_VOXY_HEADLESS_FNV1A64
        | v::vgpu::SHADER_PACKAGE_VOXY_HEADLESS_TEXTURE_FNV1A64 => Some(1),
        v::vgpu::SHADER_PACKAGE_VOXY_FIGURE_FNV1A64 => Some(2),
        v::vgpu::SHADER_PACKAGE_VOXY_FLAT_CLOUD_FNV1A64 => Some(3),
        _ => None,
    };
    if app_package.is_some_and(|id| !crate::gpu::app_shaders::present(id)) {
        return Err(VgpuError::Unsupported);
    }
    if package_digest == v::vgpu::SHADER_PACKAGE_VOXY_FLAT_CLOUD_FNV1A64
        && !crate::intel::voxy_headless_texture_target_active()
    {
        return Err(VgpuError::Unsupported);
    }
    if package_digest == v::vgpu::SHADER_PACKAGE_VOXY_HEADLESS_FNV1A64
        && !crate::intel::voxy_headless_target_active()
    {
        return Err(VgpuError::Unsupported);
    }
    if package_digest == v::vgpu::SHADER_PACKAGE_VOXY_HEADLESS_TEXTURE_FNV1A64
        && !crate::intel::voxy_headless_texture_target_active()
    {
        return Err(VgpuError::Unsupported);
    }
    if package_digest == v::vgpu::SHADER_PACKAGE_VOXY_FIGURE_FNV1A64
        && !crate::intel::voxy_figure_target_active()
    {
        return Err(VgpuError::Unsupported);
    }
    let mut broker = BROKER.lock();
    let device = lookup_device_mut(&mut broker, device_handle, principal)?;
    ensure_live(device)?;
    if !device.capabilities.contains(Capabilities::RENDER) {
        return Err(VgpuError::PermissionDenied);
    }
    if device
        .shader_modules
        .iter()
        .filter(|slot| slot.record.is_some())
        .count()
        .saturating_add(
            device
                .render_pipelines
                .iter()
                .filter(|slot| slot.record.is_some())
                .count(),
        )
        >= 64
    {
        return Err(VgpuError::QuotaExceeded);
    }
    let epoch = device.epoch;
    Ok(insert_shader_module(
        device,
        ShaderModuleRecord {
            package_digest,
            epoch,
        },
    ))
}

pub(crate) fn destroy_shader_module(
    principal: Principal,
    device_handle: DeviceHandle,
    shader_handle: ShaderModuleHandle,
) -> Result<(), VgpuError> {
    let mut broker = BROKER.lock();
    let device = lookup_device_mut(&mut broker, device_handle, principal)?;
    ensure_live(device)?;
    let (slot, generation) = decode_handle(shader_handle.raw())?;
    let entry = device
        .shader_modules
        .get_mut(slot)
        .ok_or(VgpuError::InvalidHandle)?;
    if entry.generation != generation || entry.record.take().is_none() {
        return Err(VgpuError::InvalidHandle);
    }
    Ok(())
}

// The figure pair reads two packed Uint32 attributes, not float3 positions.
fn figure_position_transforms_finite(state: &[u8; v::vgpu::VOXY_FIGURE_STATE_BYTES]) -> bool {
    [128..192, 640..652]
        .into_iter()
        .chain(
            (672..v::vgpu::VOXY_FIGURE_STATE_BYTES)
                .step_by(128)
                .map(|offset| offset..offset + 64),
        )
        .all(|range| {
            state[range]
                .chunks_exact(4)
                .all(|value| f32::from_le_bytes(value.try_into().unwrap()).is_finite())
        })
}

fn render_vertex_layout_supported(package: u64, stride: u32, position_offset: u32) -> bool {
    if package == v::vgpu::SHADER_PACKAGE_WC3_FIXED_FNV1A64 {
        return stride == 64 && position_offset == 0;
    }
    if package == v::vgpu::SHADER_PACKAGE_VOXY_FLAT_CLOUD_FNV1A64 {
        return stride == 20 && position_offset == 0;
    }
    if package == v::vgpu::SHADER_PACKAGE_VOXY_FIGURE_FNV1A64 {
        return stride == 8 && position_offset == 0;
    }
    (12..=256).contains(&stride)
        && stride.is_multiple_of(4)
        && position_offset.is_multiple_of(4)
        && position_offset.saturating_add(12) <= stride
}

pub(crate) fn create_render_pipeline(
    principal: Principal,
    device_handle: DeviceHandle,
    shader_handle: ShaderModuleHandle,
    vertex_stride: u32,
    position_offset: u32,
) -> Result<RenderPipelineHandle, VgpuError> {
    let mut broker = BROKER.lock();
    let device = lookup_device_mut(&mut broker, device_handle, principal)?;
    ensure_live(device)?;
    if device
        .render_pipelines
        .iter()
        .filter(|slot| slot.record.is_some())
        .count()
        >= 64
    {
        return Err(VgpuError::QuotaExceeded);
    }
    let shader = lookup_shader_module(device, shader_handle)?;
    if shader.epoch != device.epoch {
        return Err(VgpuError::InvalidHandle);
    }
    if !render_vertex_layout_supported(shader.package_digest, vertex_stride, position_offset) {
        return Err(VgpuError::Unsupported);
    }
    if shader.package_digest == SHADER_PACKAGE_CLIP_POSITION3_UV_TEXTURE_FNV1A64
        && position_offset.saturating_add(20) > vertex_stride
    {
        return Err(VgpuError::Unsupported);
    }
    if matches!(
        shader.package_digest,
        v::vgpu::SHADER_PACKAGE_VOXY_HEADLESS_FNV1A64
            | v::vgpu::SHADER_PACKAGE_VOXY_HEADLESS_TEXTURE_FNV1A64
    ) && (vertex_stride != 32 || position_offset != 0)
    {
        return Err(VgpuError::Unsupported);
    }
    let record = RenderPipelineRecord {
        package_digest: shader.package_digest,
        vertex_stride,
        position_offset,
        epoch: device.epoch,
    };
    Ok(insert_render_pipeline(device, record))
}

pub(crate) fn destroy_render_pipeline(
    principal: Principal,
    device_handle: DeviceHandle,
    pipeline_handle: RenderPipelineHandle,
) -> Result<(), VgpuError> {
    let mut broker = BROKER.lock();
    let device = lookup_device_mut(&mut broker, device_handle, principal)?;
    ensure_live(device)?;
    let (slot, generation) = decode_handle(pipeline_handle.raw())?;
    let entry = device
        .render_pipelines
        .get_mut(slot)
        .ok_or(VgpuError::InvalidHandle)?;
    if entry.generation != generation || entry.record.take().is_none() {
        return Err(VgpuError::InvalidHandle);
    }
    Ok(())
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub(crate) struct Ui4IndexedDrawDescriptor {
    pub(crate) surface: SurfaceHandle,
    pub(crate) pipeline: RenderPipelineHandle,
    pub(crate) vertex_buffer: BufferHandle,
    pub(crate) index_buffer: BufferHandle,
    pub(crate) vertex_offset: usize,
    pub(crate) index_offset: usize,
    pub(crate) index_count: u32,
    pub(crate) first_index: u32,
    pub(crate) base_vertex: i32,
    pub(crate) topology: crate::intel::render::ResidentScenePrimitiveTopology,
    pub(crate) clear_rgba8_srgb: u32,
    pub(crate) sampled_texture: BufferHandle,
    pub(crate) texture_width: u32,
    pub(crate) texture_height: u32,
    pub(crate) texture_pitch: u32,
    pub(crate) sampler_flags: u32,
    pub(crate) load_color: bool,
    pub(crate) retain_texture: bool,
    pub(crate) stream_resources: bool,
    pub(crate) depth_flags: u32,
    pub(crate) sample_count: u8,
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub(crate) struct Ui4IndexedBatchDrawDescriptor {
    pub(crate) index_count: u32,
    pub(crate) first_index: u32,
    pub(crate) base_vertex: i32,
    pub(crate) rgba8_srgb: u32,
    pub(crate) topology: crate::intel::render::ResidentScenePrimitiveTopology,
    /// Zero selects the resident renderer default. Nonzero is valid only for
    /// PointList and is already bounded by the C-ABI broker.
    pub(crate) point_width_px: u32,
    pub(crate) line_width_1px: bool,
}

pub(crate) struct Ui4IndexedBatchDescriptor {
    pub(crate) surface: SurfaceHandle,
    pub(crate) pipeline: RenderPipelineHandle,
    pub(crate) vertex_buffer: BufferHandle,
    pub(crate) index_buffer: BufferHandle,
    pub(crate) vertex_offset: usize,
    pub(crate) index_offset: usize,
    pub(crate) clear_rgba8_srgb: u32,
    pub(crate) draws: Vec<Ui4IndexedBatchDrawDescriptor>,
    pub(crate) load_color: bool,
}

pub(crate) struct Ui4SurfaceIndexedCompletion {
    pub(crate) window_id: u32,
    pub(crate) surface: SurfaceInfo,
    pub(crate) release: crate::intel::render::ResidentSceneReleaseFence,
    pub(crate) point: TimelinePoint,
}

/// An `Ok` scene result can still report an accepted, unretired GPU batch.
/// Require the complete exact-target proof before releasing any resources
/// referenced by the indexed submission.
fn ui4_indexed_target_release(
    rendered: &Result<crate::intel::render::ResidentSceneFrameResult, &'static str>,
    expected_draws: usize,
    phys: u64,
    bytes: usize,
) -> Option<crate::intel::render::ResidentSceneReleaseFence> {
    let result = rendered.as_ref().ok()?;
    if !result.frame_complete
        || result.completion_error().is_some()
        || result.completed_draws != expected_draws
        || result.requested_draws != expected_draws
        || result.present_copy_performed
    {
        return None;
    }
    result
        .release_fence
        .filter(|release| release.matches(phys, bytes))
}

fn ui4_single_indexed_topology_valid(
    topology: crate::intel::render::ResidentScenePrimitiveTopology,
    index_count: u32,
) -> bool {
    use crate::intel::render::ResidentScenePrimitiveTopology;

    matches!(
        topology,
        ResidentScenePrimitiveTopology::TriangleList
            | ResidentScenePrimitiveTopology::QuadList
            | ResidentScenePrimitiveTopology::LineList
    ) && topology.accepts_index_count(index_count as usize)
}

fn ui4_colored_line_contract_valid(
    package: u64,
    depth_flags: u32,
    load_color: bool,
    sample_count: u8,
) -> bool {
    package == v::vgpu::SHADER_PACKAGE_VOXY_HEADLESS_FNV1A64
        && depth_flags == 0
        && !load_color
        && sample_count == 1
}

fn ui4_indexed_msaa_target_supported(
    adapter: PhysicalAdapterInfo,
    width: u32,
    height: u32,
    samples: u8,
) -> bool {
    adapter.vendor_id == 0x8086
        && crate::intel::render::indexed_msaa_target_supported(
            adapter.device_id,
            adapter.revision_id,
            width,
            height,
            samples,
        )
}

fn canonicalize_ui4_single_indexed_winding(
    vertices: &[[f32; 5]],
    indices: &mut [u32],
    topology: crate::intel::render::ResidentScenePrimitiveTopology,
) {
    // The authenticated package exposes cull-none WebGPU semantics while
    // the current resident fixed-function packet accepts one canonical
    // triangle winding. Preserve a native quad's complete four-index
    // perimeter for hardware assembly.
    if topology != crate::intel::render::ResidentScenePrimitiveTopology::TriangleList {
        return;
    }
    for triangle in indices.chunks_exact_mut(3) {
        let a = vertices[triangle[0] as usize];
        let b = vertices[triangle[1] as usize];
        let c = vertices[triangle[2] as usize];
        let area = (b[0] - a[0]) * (c[1] - a[1]) - (b[1] - a[1]) * (c[0] - a[0]);
        if area < 0.0 {
            triangle.swap(1, 2);
        }
    }
}

/// Gen12 has no LINE_LOOP VF value. Preserve the API topology through broker
/// validation, then make its sole implied edge explicit in the renderer-owned
/// index copy before the draw is encoded as a native line strip.
fn materialize_ui4_line_loop(
    indices: &mut Vec<u32>,
    topology: crate::intel::render::ResidentScenePrimitiveTopology,
) {
    if topology == crate::intel::render::ResidentScenePrimitiveTopology::LineLoop {
        indices.push(indices[0]);
    }
}

#[cfg(test)]
mod ui4_single_indexed_topology_tests {
    use super::{
        canonicalize_ui4_single_indexed_winding, materialize_ui4_line_loop,
        ui4_colored_line_contract_valid, ui4_single_indexed_topology_valid,
    };
    use crate::intel::render::ResidentScenePrimitiveTopology as Topology;

    #[test]
    fn admits_complete_triangle_quad_and_line_lists_only() {
        assert!(ui4_single_indexed_topology_valid(Topology::TriangleList, 3));
        assert!(ui4_single_indexed_topology_valid(Topology::TriangleList, 6));
        assert!(ui4_single_indexed_topology_valid(Topology::QuadList, 4));
        assert!(ui4_single_indexed_topology_valid(Topology::QuadList, 8));
        assert!(ui4_single_indexed_topology_valid(Topology::LineList, 2));
        assert!(ui4_single_indexed_topology_valid(Topology::LineList, 8));
        for (topology, count) in [
            (Topology::TriangleList, 0),
            (Topology::TriangleList, 4),
            (Topology::QuadList, 0),
            (Topology::QuadList, 6),
            (Topology::LineList, 3),
            (Topology::QuadStrip, 4),
            (Topology::TriangleFan, 4),
            (Topology::TriangleListAdj, 6),
        ] {
            assert!(!ui4_single_indexed_topology_valid(topology, count));
        }
    }

    #[test]
    fn colored_lines_admit_only_the_untextured_single_sample_contract() {
        let package = v::vgpu::SHADER_PACKAGE_VOXY_HEADLESS_FNV1A64;
        assert!(ui4_colored_line_contract_valid(package, 0, false, 1));
        assert!(!ui4_colored_line_contract_valid(v::vgpu::SHADER_PACKAGE_VOXY_HEADLESS_TEXTURE_FNV1A64, 0, false, 1));
        assert!(!ui4_colored_line_contract_valid(package, 1, false, 1));
        assert!(!ui4_colored_line_contract_valid(package, 0, true, 1));
        assert!(!ui4_colored_line_contract_valid(package, 0, false, 4));
    }

    #[test]
    fn native_quad_perimeters_are_preserved_while_triangle_winding_is_canonicalized() {
        let vertices = [
            [-1.0, -1.0, 0.0, 0.0, 1.0],
            [1.0, -1.0, 0.0, 1.0, 1.0],
            [1.0, 1.0, 0.0, 1.0, 0.0],
            [-1.0, 1.0, 0.0, 0.0, 0.0],
        ];
        for original in [[0, 1, 2, 3], [3, 2, 1, 0]] {
            let mut quad = original;
            canonicalize_ui4_single_indexed_winding(&vertices, &mut quad, Topology::QuadList);
            assert_eq!(quad, original);
        }
        let mut triangles = [0, 2, 1, 0, 3, 2];
        canonicalize_ui4_single_indexed_winding(&vertices, &mut triangles, Topology::TriangleList);
        assert_eq!(triangles, [0, 1, 2, 0, 2, 3]);
    }

    #[test]
    fn line_loop_materializes_only_the_implied_closing_edge() {
        let mut line_loop = alloc::vec![3, 7, 11, 15];
        materialize_ui4_line_loop(&mut line_loop, Topology::LineLoop);
        assert_eq!(line_loop, [3, 7, 11, 15, 3]);

        let mut line_strip = alloc::vec![3, 7, 11, 15];
        materialize_ui4_line_loop(&mut line_strip, Topology::LineStrip);
        assert_eq!(line_strip, [3, 7, 11, 15]);
    }
}

// Aggregate successful fixed-GL submissions. These phases are nested in the
// Blueprint's submit wall time; GPU polling is nested in render time.

// Cloud-only successful submission wall times. GPU polling is included in
// render time; these are not hardware GPU timestamps or producer upload time.
#[derive(Default)]
struct CloudDrawTimes {
    extent: (u32, u32),
    samples: u64,
    phases: [u64; 5],
    total_ns: u64,
    max_total_ns: u64,
    max_render_ns: u64,
}
static CLOUD_DRAW_TIMES: spin::Mutex<CloudDrawTimes> = spin::Mutex::new(CloudDrawTimes {
    extent: (0, 0),
    samples: 0,
    phases: [0; 5],
    total_ns: 0,
    max_total_ns: 0,
    max_render_ns: 0,
});
fn record_cloud_draw_times(extent: (u32, u32), phases: [u64; 5], total_ns: u64) {
    let report = {
        let mut totals = CLOUD_DRAW_TIMES.lock();
        if totals.extent != extent {
            *totals = CloudDrawTimes {
                extent,
                ..Default::default()
            };
        }
        totals.samples += 1;
        for (sum, value) in totals.phases.iter_mut().zip(phases) {
            *sum = sum.saturating_add(value);
        }
        totals.total_ns = totals.total_ns.saturating_add(total_ns);
        totals.max_total_ns = totals.max_total_ns.max(total_ns);
        totals.max_render_ns = totals.max_render_ns.max(phases[2]);
        if totals.samples >= 128 {
            Some(core::mem::replace(
                &mut *totals,
                CloudDrawTimes {
                    extent,
                    ..Default::default()
                },
            ))
        } else {
            None
        }
    };
    if let Some(t) = report {
        let average_us = |ns: u64| ns / t.samples / 1000;
        crate::log_important!(target: "render";
            "voxy-clouds: phase=timing samples={} target={}x{} avg_prepare_us={} avg_mesh_us={} avg_render_us={} avg_retire_us={} avg_gpu_poll_us={} avg_total_us={} max_render_us={} max_total_us={} scope=successful-cloud-submissions-wall-time-poll-nested-in-render\n",
            t.samples, extent.0, extent.1,
            average_us(t.phases[0]), average_us(t.phases[1]), average_us(t.phases[2]),
            average_us(t.phases[3]), average_us(t.phases[4]), average_us(t.total_ns),
            t.max_render_ns / 1000, t.max_total_ns / 1000);
    }
}

/// Resolve one bounded WGPU indexed draw into the existing authenticated
/// Render frontier. The broker understands only byte layouts, opaque handles,
/// and the admitted shader-package interface.
/// DECONSTRUCT AFTER THE CATCH: mark texture staging under BROKER and report
/// a watchdog-cancelled, unpublished mapping as retryable draw backpressure.
pub(crate) fn submit_ui4_indexed_draw(
    principal: Principal,
    device_handle: DeviceHandle,
    queue_handle: QueueHandle,
    draw: Ui4IndexedDrawDescriptor,
) -> Result<Ui4SurfaceIndexedCompletion, VgpuError> {
    submit_ui4_indexed_draw_with_skin(principal, device_handle, queue_handle, draw, None)
}

pub(crate) fn submit_ui4_indexed_draw_with_skin(
    principal: Principal,
    device_handle: DeviceHandle,
    queue_handle: QueueHandle,
    draw: Ui4IndexedDrawDescriptor,
    live_skin: Option<emomodel_live_skin::LiveSkinFrame<'_>>,
) -> Result<Ui4SurfaceIndexedCompletion, VgpuError> {
    let timing_start = crate::chronos::monotonic_nanos();
    let packed_skin_bytes = live_skin.as_ref().and_then(|frame| frame.packed_bytes);
    let snapshot_stamp = || {
        if !draw.stream_resources {
            return 0;
        }
        use core::arch::x86_64::{_mm_lfence, _rdtsc};
        unsafe {
            _mm_lfence();
            let ticks = _rdtsc();
            _mm_lfence();
            ticks
        }
    };
    let snapshot_started = snapshot_stamp();
    let snapshot_lock_ticks;
    let mut snapshot_index_ticks = 0;
    let mut snapshot_vertex_ticks = 0;
    let unsupported = |reason: &'static str| {
        crate::log_warn!(target: "vgpu";
            "vgpu-indexed: rejected reason={} flags=0x{:X} samples={} indices={} vertex_offset={} texture={}x{} pitch={} sampler=0x{:X}\n",
            reason, draw.depth_flags, draw.sample_count, draw.index_count, draw.vertex_offset,
            draw.texture_width, draw.texture_height, draw.texture_pitch, draw.sampler_flags,
        );
        VgpuError::Unsupported
    };
    let mut flags = draw.depth_flags;
    if draw.load_color {
        flags |= v::vgpu::INDEXED_DRAW_LOAD_COLOR;
    }
    flags |= match draw.sample_count {
        1 => 0,
        2 => v::vgpu::INDEXED_DRAW_MSAA2,
        4 => v::vgpu::INDEXED_DRAW_MSAA4,
        _ => return Err(unsupported("indexed-msaa-samples")),
    };
    if !v::vgpu::indexed_draw_flags_valid(flags)
        || !ui4_single_indexed_topology_valid(draw.topology, draw.index_count)
        || draw.base_vertex != 0
        || (live_skin.is_some() && !draw.stream_resources)
    {
        return Err(unsupported("draw-contract"));
    }
    let msaa = draw.sample_count != 1;
    let msaa_adapter = if msaa {
        Some(require_physical()?.adapter_info())
    } else {
        None
    };
    let geometry_clear = draw.depth_flags & v::vgpu::INDEXED_DRAW_GEOMETRY_CLEAR != 0;
    let (
        window_id,
        phys,
        producer_gpu,
        bytes,
        width,
        height,
        pitch,
        vertices,
        indices,
        sampled_texture,
        indexed_atlas_source,
        drawable_depth,
        figure_state,
        voxy_camera,
        voxy_update,
        flat_clouds,
    ) = {
        let lock_started = snapshot_stamp();
        let mut broker = BROKER.lock();
        snapshot_lock_ticks = snapshot_stamp().saturating_sub(lock_started);
        let device = lookup_device_mut(&mut broker, device_handle, principal)?;
        ensure_live(device)?;
        if device.indexed_stream.quarantined {
            return Err(VgpuError::DeviceLost);
        }
        if device.picasso_setup_in_flight
            || device.voxy_stream_in_flight
            || device.indexed_stream.lease.is_some()
        {
            return Err(VgpuError::Busy);
        }
        if !device.capabilities.contains(Capabilities::RENDER)
            || !device.capabilities.contains(Capabilities::PRESENT)
        {
            return Err(VgpuError::PermissionDenied);
        }
        let pipeline = lookup_render_pipeline(device, draw.pipeline)?;
        if pipeline.epoch != device.epoch
            || (pipeline.package_digest != SHADER_PACKAGE_CLIP_POSITION3_RGBA_FNV1A64
                && pipeline.package_digest != SHADER_PACKAGE_CLIP_POSITION3_UV_TEXTURE_FNV1A64
                && pipeline.package_digest != v::vgpu::SHADER_PACKAGE_VOXY_HEADLESS_FNV1A64
                && pipeline.package_digest != v::vgpu::SHADER_PACKAGE_VOXY_HEADLESS_TEXTURE_FNV1A64
                && pipeline.package_digest != v::vgpu::SHADER_PACKAGE_VOXY_FIGURE_FNV1A64
                && pipeline.package_digest != v::vgpu::SHADER_PACKAGE_VOXY_FLAT_CLOUD_FNV1A64)
        {
            return Err(VgpuError::InvalidHandle);
        }
        let flat_clouds =
            pipeline.package_digest == v::vgpu::SHADER_PACKAGE_VOXY_FLAT_CLOUD_FNV1A64;
        if flat_clouds
            && (!crate::intel::voxy_headless_texture_target_active()
                || geometry_clear
                || draw.sampled_texture.raw() == 0)
        {
            return Err(unsupported("flat-cloud-contract"));
        }
        let figure = pipeline.package_digest == v::vgpu::SHADER_PACKAGE_VOXY_FIGURE_FNV1A64;
        if figure
            && (!crate::intel::voxy_figure_target_active()
                || geometry_clear
                || draw.vertex_offset != v::vgpu::VOXY_FIGURE_STATE_BYTES
                || draw.sampled_texture.raw() == 0
                || draw.topology
                    != crate::intel::render::ResidentScenePrimitiveTopology::TriangleList
                || draw.depth_flags
                    & (v::vgpu::INDEXED_DRAW_DRAWABLE_DEPTH
                        | v::vgpu::INDEXED_DRAW_DEPTH_TEST
                        | v::vgpu::INDEXED_DRAW_DEPTH_WRITE)
                    != (v::vgpu::INDEXED_DRAW_DRAWABLE_DEPTH
                        | v::vgpu::INDEXED_DRAW_DEPTH_TEST
                        | v::vgpu::INDEXED_DRAW_DEPTH_WRITE)
                || !matches!(
                    (draw.depth_flags & v::vgpu::INDEXED_DRAW_DEPTH_COMPARE_MASK)
                        >> v::vgpu::INDEXED_DRAW_DEPTH_COMPARE_SHIFT,
                    3 | 6
                ))
        {
            return Err(unsupported("voxy-figure-layout"));
        }

        let voxy_textured =
            pipeline.package_digest == v::vgpu::SHADER_PACKAGE_VOXY_HEADLESS_TEXTURE_FNV1A64;
        let voxy = voxy_textured
            || pipeline.package_digest == v::vgpu::SHADER_PACKAGE_VOXY_HEADLESS_FNV1A64;
        if draw.topology == crate::intel::render::ResidentScenePrimitiveTopology::LineList
            && !ui4_colored_line_contract_valid(
                pipeline.package_digest,
                draw.depth_flags,
                draw.load_color,
                draw.sample_count,
            )
        {
            return Err(unsupported("colored-line-contract"));
        }
        let voxy_target = if voxy_textured {
            crate::intel::voxy_headless_texture_target_active()
        } else {
            crate::intel::voxy_headless_target_active()
        };
        if voxy
            && (!voxy_target
                || geometry_clear
                || draw.vertex_offset != 80
                || (draw.sampled_texture.raw() != 0) != voxy_textured
                || (draw.topology
                    != crate::intel::render::ResidentScenePrimitiveTopology::TriangleList
                    && (voxy_textured
                        || draw.topology
                            != crate::intel::render::ResidentScenePrimitiveTopology::LineList)))
        {
            return Err(unsupported("voxy-headless-layout"));
        }

        let textured = flat_clouds
            || figure
            || voxy_textured
            || pipeline.package_digest == SHADER_PACKAGE_CLIP_POSITION3_UV_TEXTURE_FNV1A64;
        let indexed_atlas_source = if draw.stream_resources {
            if pipeline.package_digest != SHADER_PACKAGE_CLIP_POSITION3_UV_TEXTURE_FNV1A64
                || draw.topology != crate::intel::render::ResidentScenePrimitiveTopology::TriangleList
                || draw.depth_flags != 0
                || draw.load_color
                || draw.retain_texture
            {
                return Err(unsupported("indexed-stream-contract"));
            }
            Some(indexed_stream_atlas_source(
                lookup_buffer(device, draw.sampled_texture)?,
                &draw,
            )?)
        } else {
            None
        };
        if (draw.retain_texture || voxy_textured)
            && textured
            && !geometry_clear
            && lookup_buffer(device, draw.sampled_texture)?.usage != BUFFER_USAGE_MAP_WRITE
        {
            return Err(unsupported("retained-texture-usage"));
        }
        if textured
            && !geometry_clear
            && draw.sampler_flags
                != if voxy_textured || figure {
                    0
                } else {
                    SAMPLER_ADDRESS_U_REPEAT | SAMPLER_ADDRESS_V_REPEAT
                }
        {
            return Err(unsupported("sampler-contract"));
        }
        let vertex_stride = pipeline.vertex_stride as usize;
        let position_offset = pipeline.position_offset as usize;
        if let Some(adapter) = msaa_adapter {
            if pipeline.package_digest != SHADER_PACKAGE_CLIP_POSITION3_UV_TEXTURE_FNV1A64
                || draw.topology != crate::intel::render::ResidentScenePrimitiveTopology::TriangleList
                || draw.sampled_texture.raw() == 0
                || draw.retain_texture
            {
                return Err(unsupported("indexed-msaa-draw"));
            }
            // Validate the drawable before reserving the queue or staging GPU
            // resources. Unsupported requests leave the lease untouched.
            let surface = lookup_surface_mut(device, draw.surface)?;
            if !ui4_indexed_msaa_target_supported(
                adapter,
                surface.width,
                surface.height,
                draw.sample_count,
            ) {
                return Err(unsupported("indexed-msaa-target"));
            }
        }
        // Validate both handles before setting either in-flight bit.
        let surface_epoch = device.epoch;
        {
            let surface = lookup_surface_mut(device, draw.surface)?;
            if surface.epoch != surface_epoch || surface.in_flight != 1 {
                return Err(VgpuError::Busy);
            }
            let window = surface.window_id;
            if let Some(frame) = &live_skin
                && !device.indexed_stream.live_skin.as_ref().is_some_and(|skin| skin.accepts(window, frame))
            {
                return Err(unsupported("live-skin-frame"));
            }
            let queue = lookup_queue_mut(device, queue_handle)?;
            if queue.class != QueueClass::Render || queue.in_flight != 0 {
                return Err(VgpuError::Busy);
            }
            queue.in_flight = 1;
        }
        let (window_id, phys, producer_gpu, bytes, width, height, pitch) = {
            let surface = lookup_surface_mut(device, draw.surface)?;
            surface.in_flight = 2;
            (
                surface.window_id,
                surface.phys,
                surface.producer_gpu,
                surface.bytes,
                surface.width,
                surface.height,
                surface.pitch,
            )
        };
        let copied = (|| {
            let depth = if !figure && draw.depth_flags & v::vgpu::INDEXED_DRAW_DRAWABLE_DEPTH != 0 {
                let existing = device
                    .drawable_depths
                    .iter()
                    .position(|(id, _)| *id == window_id);
                if let Some(index) = existing {
                    if !device.drawable_depths[index].1.matches(width, height) {
                        // New/resized attachments are initialized by the GPU before use.
                        let old = &device.drawable_depths[index].1;
                        if Arc::strong_count(old) != 1 {
                            return Err(VgpuError::Busy);
                        }
                        if !crate::intel::render::release_drawable_depth(old) {
                            device.lost = true;
                            device.picasso_carrier_quarantined = true;
                            return Err(VgpuError::DeviceLost);
                        }
                        device.memory_used = device.memory_used.saturating_sub(old.bytes());
                        device.drawable_depths.swap_remove(index);
                    }
                }
                if let Some((_, depth)) = device
                    .drawable_depths
                    .iter()
                    .find(|(id, _)| *id == window_id)
                {
                    Some(Arc::clone(depth))
                } else {
                    let bytes = crate::intel::render::drawable_depth_bytes(width, height)
                        .ok_or_else(|| unsupported("depth-extent"))?;
                    if device.drawable_depths.len() >= 16
                        || device.memory_used.saturating_add(bytes) > device.quota.memory_bytes
                    {
                        crate::log_warn!(target: "vgpu";
                            "vgpu-indexed: quota-exceeded resource=depth used={} request={} quota={} target={}x{}\n",
                            device.memory_used, bytes, device.quota.memory_bytes, width, height);
                        return Err(VgpuError::QuotaExceeded);
                    }
                    let depth = Arc::new(crate::intel::render::create_drawable_depth(width, height).map_err(|reason| {
                        crate::log_warn!(target: "vgpu";
                            "vgpu-indexed: resource-failed resource=depth reason={} bytes={} target={}x{}\n", reason, bytes, width, height);
                        VgpuError::OutOfMemory
                    })?);
                    crate::log_info!(target: "render";
                        "vgpu-indexed: depth-created window={} target={}x{} flags=0x{:X} initialization=gpu-clear\n",
                        window_id, width, height, draw.depth_flags,
                    );
                    device.memory_used += depth.bytes();
                    device.drawable_depths.push((window_id, Arc::clone(&depth)));
                    Some(depth)
                }
            } else {
                None
            };

            let (vertices, indices, voxy_camera, voxy_update) = if voxy {
                let update = stage_voxy_stream_update(device, &draw)?;
                (Vec::new(), Vec::new(), Some(update.camera), Some(update))
            } else {
                let index_started = snapshot_stamp();
                let index_record = lookup_buffer(device, draw.index_buffer)?;
                if index_record.usage & BUFFER_USAGE_INDEX == 0 {
                    return Err(VgpuError::PermissionDenied);
                }
                let first_index_bytes = (draw.first_index as usize)
                    .checked_mul(4)
                    .ok_or_else(|| unsupported("first-index-overflow"))?;
                let index_start = draw
                    .index_offset
                    .checked_add(first_index_bytes)
                    .ok_or_else(|| unsupported("index-offset-overflow"))?;
                let index_bytes = (draw.index_count as usize)
                    .checked_mul(4)
                    .ok_or_else(|| unsupported("index-count-overflow"))?;
                let index_end = index_start
                    .checked_add(index_bytes)
                    .ok_or_else(|| unsupported("index-end-overflow"))?;
                if index_end > index_record.bytes {
                    return Err(unsupported("index-bounds"));
                }
                let index_virt = match index_record.backing {
                    BufferBacking::Dma { virt, .. } => virt,
                    BufferBacking::GuestPages { .. } => return Err(unsupported("index-backing")),
                };
                if !draw.stream_resources
                    || index_record.usage != (BUFFER_USAGE_MAP_WRITE | BUFFER_USAGE_INDEX)
                {
                    crate::intel::dma_flush(unsafe { index_virt.add(index_start) }, index_bytes);
                }
                let raw_indices = unsafe {
                    core::slice::from_raw_parts(index_virt.add(index_start), index_bytes)
                };
                let mut indices = Vec::new();
                indices
                    .try_reserve_exact(draw.index_count as usize)
                    .map_err(|_| VgpuError::OutOfMemory)?;
                for raw in raw_indices.chunks_exact(4) {
                    indices.push(u32::from_le_bytes(raw.try_into().expect("four-byte index")));
                }
                let vertex_count = indices
                    .iter()
                    .copied()
                    .max()
                    .ok_or_else(|| unsupported("empty-indices"))?
                    as usize
                    + 1;
                let vertex_started = snapshot_stamp();
                snapshot_index_ticks = vertex_started.saturating_sub(index_started);
                let vertex_record = lookup_buffer(device, draw.vertex_buffer)?;
                if vertex_record.usage & BUFFER_USAGE_VERTEX == 0 {
                    return Err(VgpuError::PermissionDenied);
                }
                let vertex_bytes = if let Some(declared) = packed_skin_bytes {
                    let expected = device
                        .indexed_stream
                        .live_skin
                        .as_ref()
                        .and_then(|skin| skin.packed_bytes(vertex_count, indices.len()));
                    if expected != Some(declared) || vertex_record.uploaded_prefix_bytes != declared {
                        crate::log_error!(target: "vgpu";
                            "EmoModel packed skin contract failed: vertices={} indices={} expected_bytes={:?} declared_bytes={} uploaded_bytes={}\n",
                            vertex_count, indices.len(), expected, declared, vertex_record.uploaded_prefix_bytes);
                        return Err(VgpuError::InvalidSkinInput);
                    }
                    declared
                } else {
                    vertex_count
                        .checked_mul(vertex_stride)
                        .ok_or_else(|| unsupported("vertex-count-overflow"))?
                };
                let vertex_end = draw
                    .vertex_offset
                    .checked_add(vertex_bytes)
                    .ok_or_else(|| unsupported("vertex-end-overflow"))?;
                if vertex_end > vertex_record.bytes {
                    return Err(unsupported("vertex-bounds"));
                }
                let vertex_virt = match vertex_record.backing {
                    BufferBacking::Dma { virt, .. } => virt,
                    BufferBacking::GuestPages { .. } => return Err(unsupported("vertex-backing")),
                };
                if !draw.stream_resources
                    || vertex_record.usage != (BUFFER_USAGE_MAP_WRITE | BUFFER_USAGE_VERTEX)
                {
                    crate::intel::dma_flush(
                        unsafe { vertex_virt.add(draw.vertex_offset) },
                        vertex_end - draw.vertex_offset,
                    );
                }
                let attribute_bytes = if figure {
                    8
                } else if textured {
                    20
                } else {
                    12
                };
                let mut vertices = Vec::new();
                vertices
                    .try_reserve_exact(vertex_count)
                    .map_err(|_| VgpuError::OutOfMemory)?;
                if packed_skin_bytes.is_some() {
                    // The live draw decoder cleared vertex_offset and the
                    // count, layout and written-byte prefix matched above.
                    let raw = unsafe { core::slice::from_raw_parts(vertex_virt, vertex_bytes) };
                    device.indexed_stream.live_skin.as_ref()
                        .ok_or(VgpuError::InvalidSkinInput)?
                        .unpack_vertices(raw, &mut vertices);
                } else {
                    for vertex in 0..vertex_count {
                        let start = draw.vertex_offset + vertex * vertex_stride + position_offset;
                        let raw = unsafe {
                            core::slice::from_raw_parts(vertex_virt.add(start), attribute_bytes)
                        };
                        let mut attributes = [0.0; 5];
                        for (component, bytes) in attributes.iter_mut().zip(raw.chunks_exact(4)) {
                            *component = f32::from_le_bytes(bytes.try_into().unwrap());
                        }
                        vertices.push(attributes);
                    }
                }
                snapshot_vertex_ticks = snapshot_stamp().saturating_sub(vertex_started);
                (vertices, indices, None, None)
            };
            let figure_state = if figure {
                let record = lookup_buffer(device, draw.vertex_buffer)?;
                if record.bytes < v::vgpu::VOXY_FIGURE_STATE_BYTES {
                    return Err(unsupported("figure-state-bounds"));
                }
                let virt = match record.backing {
                    BufferBacking::Dma { virt, .. } => virt,
                    BufferBacking::GuestPages { .. } => {
                        return Err(unsupported("figure-state-backing"));
                    }
                };
                let mut state = [0u8; v::vgpu::VOXY_FIGURE_STATE_BYTES];
                state.copy_from_slice(unsafe {
                    core::slice::from_raw_parts(virt, v::vgpu::VOXY_FIGURE_STATE_BYTES)
                });
                // Original animation normalizes zero-scaled hidden bones,
                // producing NaNs in their unused normal matrices. Validate
                // position transforms; retain the authored normal payload.
                if !figure_position_transforms_finite(&state) {
                    return Err(unsupported("figure-pose-nonfinite"));
                }
                Some(state)
            } else {
                None
            };

            // Voxy's mutable atlas is staged after dropping BROKER: resident
            // mapping takes the Render0 execution lease and must not invert
            // that executor's broker lock order.
            let texture = if voxy_textured || figure || draw.stream_resources {
                None
            } else if textured && !geometry_clear {
                let shape = [
                    draw.texture_width,
                    draw.texture_height,
                    draw.texture_pitch,
                    draw.sampler_flags,
                ];
                let cached = lookup_buffer(device, draw.sampled_texture)?
                    .sampled
                    .as_ref()
                    .filter(|cache| (draw.retain_texture || voxy_textured) && cache.shape == shape)
                    .map(|cache| Arc::clone(&cache.resident));
                if let Some(cached) = cached {
                    Some(cached)
                } else {
                    let texture_probe = super::render0_lock_watchdog::indexed_texture(
                        match principal {
                            Principal::HullGuest(vm) => Some(vm),
                            _ => None,
                        },
                    );
                    let released =
                        release_sampled_buffer(lookup_buffer_mut(device, draw.sampled_texture)?)?;
                    device.memory_used = device.memory_used.saturating_sub(released);
                    let texture_record = lookup_buffer(device, draw.sampled_texture)?;
                    let texture_bytes = usize::try_from(
                        u64::from(draw.texture_pitch) * u64::from(draw.texture_height),
                    )
                    .map_err(|_| unsupported("texture-size-overflow"))?;
                    if texture_record.usage & BUFFER_USAGE_MAP_WRITE == 0
                        || draw.texture_width == 0
                        || draw.texture_height == 0
                        || draw.texture_pitch < draw.texture_width.saturating_mul(4)
                        || draw.texture_pitch % 4 != 0
                        || texture_bytes > texture_record.bytes
                    {
                        return Err(unsupported("texture-shape"));
                    }
                    if device.memory_used.saturating_add(texture_bytes) > device.quota.memory_bytes
                    {
                        crate::log_warn!(target: "vgpu";
                            "vgpu-indexed: quota-exceeded resource=resident-texture used={} request={} quota={} texture={}x{} pitch={}\n",
                            device.memory_used, texture_bytes, device.quota.memory_bytes,
                            draw.texture_width, draw.texture_height, draw.texture_pitch);
                        return Err(VgpuError::QuotaExceeded);
                    }
                    let texture_virt = match texture_record.backing {
                        BufferBacking::Dma { virt, .. } => virt,
                        BufferBacking::GuestPages { .. } => {
                            return Err(unsupported("texture-backing"));
                        }
                    };
                    crate::intel::dma_flush(unsafe { texture_virt.add(0) }, texture_bytes);
                    let texture_bytes =
                        unsafe { core::slice::from_raw_parts(texture_virt, texture_bytes) };
                    let resident = Arc::new(
                        crate::intel::render::create_resident_sampled_rgba8_texture(
                            draw.texture_width,
                            draw.texture_height,
                            draw.texture_pitch,
                            draw.sampler_flags,
                            texture_bytes,
                        )
                        .map_err(|reason| {
                            if texture_probe.map_aborted() {
                                return VgpuError::Busy;
                            }
                            crate::log_warn!(target: "vgpu";
                                "vgpu-indexed: resource-failed resource=texture reason={} bytes={} shape={}x{}\n",
                                reason, texture_bytes.len(), draw.texture_width, draw.texture_height);
                            VgpuError::OutOfMemory
                        })?,
                    );
                    if draw.retain_texture || voxy_textured {
                        lookup_buffer_mut(device, draw.sampled_texture)?.sampled =
                            Some(SampledBufferCache {
                                shape,
                                bytes: texture_bytes.len(),
                                streaming: false,
                                resident: Arc::clone(&resident),
                            });
                        device.memory_used = device.memory_used.saturating_add(texture_bytes.len());
                    }
                    Some(resident)
                }
            } else {
                None
            };
            Ok((vertices, indices, texture, depth, figure_state, voxy_camera, voxy_update))
        })();
        let (
            vertices,
            mut indices,
            sampled_texture,
            drawable_depth,
            figure_state,
            voxy_camera,
            voxy_update,
        ) = match copied {
            Ok(copied) => copied,
            Err(error) => {
                lookup_surface_mut(device, draw.surface)?.in_flight = 1;
                lookup_queue_mut(device, queue_handle)?.in_flight = 0;
                return Err(error);
            }
        };
        if draw.stream_resources {
            lookup_buffer_mut(device, draw.sampled_texture)?.in_flight = 1;
            device.indexed_stream.lease = Some(IndexedStreamLease {
                queue: queue_handle,
                surface: draw.surface,
                atlas: draw.sampled_texture,
            });
        } else if figure_state.is_none() && voxy_camera.is_none() {
            canonicalize_ui4_single_indexed_winding(&vertices, &mut indices, draw.topology);
        }
        device.voxy_stream_in_flight = voxy_camera.is_some() || figure_state.is_some();
        if device.voxy_stream_in_flight {
            device.voxy_stream_owner = Some((queue_handle, draw.surface));
            lookup_buffer_mut(device, draw.vertex_buffer)?.in_flight += 1;
            lookup_buffer_mut(device, draw.index_buffer)?.in_flight += 1;
            device.voxy_stream_buffers = Some((draw.vertex_buffer, draw.index_buffer));
        }
        (
            window_id,
            phys,
            producer_gpu,
            bytes,
            width,
            height,
            pitch,
            vertices,
            indices,
            sampled_texture,
            indexed_atlas_source,
            drawable_depth,
            figure_state,
            voxy_camera,
            voxy_update,
            flat_clouds,
        )
    };
    let mut indices = indices;
    let snapshot_winding_ticks = if draw.stream_resources && packed_skin_bytes.is_none() {
        let winding_started = snapshot_stamp();
        // The snapshot owns the projected vertices. Winding can change with
        // the pose even when the client index buffer was untouched.
        canonicalize_ui4_single_indexed_winding(&vertices, &mut indices, draw.topology);
        snapshot_stamp().saturating_sub(winding_started)
    } else {
        0
    };
    let vertex_count = voxy_update
        .as_ref()
        .map_or(vertices.len(), |update| update.vertex_count);
    let index_count = voxy_update
        .as_ref()
        .map_or(indices.len(), |update| update.index_count as usize);
    let first_vertex: Option<&[f32]> = if let Some(update) = &voxy_update {
        update.first_vertex.as_ref().map(|vertex| &vertex[..])
    } else {
        vertices.first().map(|vertex| &vertex[..])
    };

    let snapshot_ticks = snapshot_stamp().saturating_sub(snapshot_started);
    let timing_prepared = crate::chronos::monotonic_nanos();
    let destination = crate::intel::gpgpu::GpgpuRgba8Surface::new(
        phys,
        producer_gpu,
        bytes,
        width,
        height,
        pitch,
    );
    let Some(destination) = destination else {
        rollback_indexed_submission_lease(principal, device_handle, queue_handle, draw.surface);
        return Err(unsupported("surface-shape"));
    };
    let cached_voxy_mesh = voxy_camera.is_some();
    let figure_prepare_diagnostic = figure_state.is_some() && {
        static LIMIT: crate::log_os::LogRateLimitState = crate::log_os::LogRateLimitState::new();
        LIMIT.observe(1, 128).should_emit()
    };
    let drawable_depth = if figure_state.is_some() {
        if figure_prepare_diagnostic {
            crate::log_important!(target: "render"; "voxy-figure: phase=depth-prepare\n");
        }
        match prepare_figure_depth(principal, device_handle, window_id, width, height) {
            Ok(depth) => Some(depth),
            Err(error) => {
                rollback_indexed_submission_lease(
                    principal,
                    device_handle,
                    queue_handle,
                    draw.surface,
                );
                return Err(error);
            }
        }
    } else {
        drawable_depth
    };
    if figure_prepare_diagnostic {
        crate::log_important!(target: "render"; "voxy-figure: phase=mesh-prepare\n");
    }
    let sampled_texture = if let Some(source) = indexed_atlas_source {
        match prepare_indexed_stream_atlas(principal, device_handle, &draw, source) {
            Ok(texture) => Some(texture),
            Err(error) => {
                rollback_indexed_submission_lease(principal, device_handle, queue_handle, draw.surface);
                return Err(error);
            }
        }
    } else {
        sampled_texture
    };
    let timing_atlas = if draw.stream_resources {
        crate::chronos::monotonic_nanos()
    } else {
        timing_prepared
    };
    let mut stream_mesh_timing = None;
    let mesh = if draw.stream_resources {
        match prepare_indexed_stream_mesh(
            principal, device_handle, &vertices, &indices, draw.topology,
        ) {
            Ok((mesh, timing)) => {
                stream_mesh_timing = timing;
                mesh
            }
            Err(error) => {
                drop(sampled_texture);
                rollback_indexed_submission_lease(principal, device_handle, queue_handle, draw.surface);
                return Err(error);
            }
        }
    } else if let Some(update) = voxy_update.as_ref() {
        match prepare_voxy_stream_mesh_raw(principal, device_handle, update, draw.topology) {
            Ok(mesh) => mesh,
            Err(error) => {
                rollback_indexed_submission_lease(
                    principal,
                    device_handle,
                    queue_handle,
                    draw.surface,
                );
                return Err(error);
            }
        }
    } else {
        match if let Some(state) = figure_state.as_ref() {
            let packed: Vec<_> = vertices
                .iter()
                .map(|v| [v[0].to_bits(), v[1].to_bits()])
                .collect();
            crate::intel::render::create_resident_voxy_figure_mesh(&packed, &indices, state)
        } else if sampled_texture.is_some() && !geometry_clear {
            crate::intel::render::create_resident_textured_indexed_mesh(
                &vertices,
                &indices,
                draw.topology,
            )
        } else {
            let positions = vertices
                .iter()
                .map(|vertex| [vertex[0], vertex[1], vertex[2]])
                .collect::<Vec<_>>();
            crate::intel::render::create_resident_indexed_mesh(&positions, &indices, draw.topology)
        } {
            Ok(mesh) => Arc::new(mesh),
            Err(reason) => {
                crate::log_warn!(target: "vgpu";
                    "vgpu-indexed: resource-failed resource=mesh reason={} vertices={} indices={} fixed={}\n",
                    reason, vertex_count, index_count, false);
                rollback_indexed_submission_lease(
                    principal,
                    device_handle,
                    queue_handle,
                    draw.surface,
                );
                return Err(VgpuError::OutOfMemory);
            }
        }
    };
    let live_skin_rows = if let Some(frame) = &live_skin {
        match emomodel_live_skin::produce(principal, device_handle, &mesh, frame) {
            Ok(rows) => rows,
            Err(error) => {
                drop(mesh);
                drop(sampled_texture);
                rollback_indexed_submission_lease(principal, device_handle, queue_handle, draw.surface);
                return Err(error);
            }
        }
    } else {
        None
    };
    let sampled_texture =
        if (voxy_camera.is_some() || figure_state.is_some()) && draw.sampled_texture.raw() != 0 {
            if figure_prepare_diagnostic {
                crate::log_important!(target: "render"; "voxy-figure: phase=atlas-prepare\n");
            }
            match prepare_voxy_atlas(principal, device_handle, &draw) {
                Ok(texture) => Some(texture),
                Err(error) => {
                    if !cached_voxy_mesh {
                        let _ = crate::intel::render::release_resident_triangle_mesh(&mesh);
                    }
                    rollback_indexed_submission_lease(
                        principal,
                        device_handle,
                        queue_handle,
                        draw.surface,
                    );
                    return Err(error);
                }
            }
        } else {
            sampled_texture
        };
    let scene_draw = crate::intel::render::ResidentSceneDraw {
        depth_flags: None,
        mesh: &mesh,
        rgba: if geometry_clear {
            if draw.load_color {
                [0; 4]
            } else {
                draw.clear_rgba8_srgb.to_le_bytes()
            }
        } else {
            SHADER_PACKAGE_CLIP_POSITION3_RGBA_COLOR.to_le_bytes()
        },
        sampled_texture: if geometry_clear {
            None
        } else {
            sampled_texture.as_deref()
        },
        fragment_contract: if flat_clouds {
            crate::intel::render::ResidentSceneFragmentContract::VoxyFlatCloud
        } else if figure_state.is_some() {
            crate::intel::render::ResidentSceneFragmentContract::VoxyFigure
        } else if voxy_camera.is_some() {
            if sampled_texture.is_some() {
                crate::intel::render::ResidentSceneFragmentContract::VoxyHeadlessTexture
            } else {
                crate::intel::render::ResidentSceneFragmentContract::VoxyHeadless
            }
        } else if packed_skin_bytes.is_some() {
            crate::intel::render::ResidentSceneFragmentContract::ClipPosition3UvTextureTwoSided
        } else if sampled_texture.is_some() && !geometry_clear {
            crate::intel::render::ResidentSceneFragmentContract::ClipPosition3UvTexture
        } else {
            crate::intel::render::ResidentSceneFragmentContract::ConstantRgba
        },
        viewport_translation_px: [0.0, 0.0],
        topology: draw.topology,
        point_width_px: 0,
        line_width_px: 0.0,
        clip_adjacency: false,
    };
    // Keep Voxygen's first draw and sparse retirement receipts visible under
    // the current bring-up profile, which suppresses Render/Info.
    let voxy_diagnostic = if voxy_camera.is_some() || figure_state.is_some() {
        static DIAGNOSTICS: crate::log_os::LogRateLimitState =
            crate::log_os::LogRateLimitState::new();
        let observation = DIAGNOSTICS.observe(3, 128);
        observation
            .should_emit()
            .then_some(observation.occurrence())
    } else {
        None
    };
    if let Some(frame) = voxy_diagnostic {
        crate::log_important!(target: "render";
            "voxy-wgpu: phase=prepared frame={} principal={:?} window={} vertices={} indices={} target={}x{} clear=0x{:08X} first_vertex={:?}\n",
            frame, principal, window_id, vertex_count, index_count, width, height,
            draw.clear_rgba8_srgb, first_vertex,
        );
    }
    let diagnostic_logs =
        if sampled_texture.is_some() && crate::log_os::flags::QUAD_TEXTURE_DIAG_PROFILE_ENABLED {
            static DIAGNOSTICS: crate::log_os::LogRateLimitState =
                crate::log_os::LogRateLimitState::new();
            DIAGNOSTICS
                .observe(
                    crate::log_os::flags::QUAD_TEXTURE_DIAG_FIRST,
                    crate::log_os::flags::QUAD_TEXTURE_DIAG_EVERY,
                )
                .should_emit()
        } else {
            false
        };
    if diagnostic_logs {
        crate::log_info!(target: "render";
            "quad-texture: phase=prepared principal={:?} pipeline={} surface={} topology={:?} vertices={} indices={} first_xyzuv={:?} texture={}x{} pitch={} sampler_flags=0x{:X} target={}x{} depth=enabled\n",
            principal, draw.pipeline.raw(), draw.surface.raw(), draw.topology, vertex_count, index_count,
            first_vertex, draw.texture_width, draw.texture_height, draw.texture_pitch,
            draw.sampler_flags, width, height,
        );
    }
    let timing_mesh = crate::chronos::monotonic_nanos();
    let rendered = if drawable_depth.is_some() || geometry_clear {
        crate::intel::render::render_drawable_depth_scene(
            core::slice::from_ref(&scene_draw),
            (!draw.load_color).then_some(draw.clear_rgba8_srgb.to_le_bytes()),
            destination,
            drawable_depth.as_deref(),
            draw.depth_flags,
            diagnostic_logs,
        )
    } else if draw.topology == crate::intel::render::ResidentScenePrimitiveTopology::LineList {
        crate::intel::render::render_resident_indexed_scene_frame_premultiplied_direct_to_surface(
            core::slice::from_ref(&scene_draw),
            Some(draw.clear_rgba8_srgb.to_le_bytes()),
            destination,
            diagnostic_logs,
        )
    } else if draw.load_color {
        crate::intel::render::render_resident_indexed_scene_frame_premultiplied_direct_to_surface(
            core::slice::from_ref(&scene_draw),
            None,
            destination,
            diagnostic_logs,
        )
    } else if msaa {
        crate::intel::render::render_resident_triangle_scene_frame_premultiplied_with_opaque_depth_msaa_direct_to_surface(
            core::slice::from_ref(&scene_draw),
            Some(draw.clear_rgba8_srgb.to_le_bytes()),
            destination,
            diagnostic_logs,
            draw.sample_count,
        )
    } else {
        crate::intel::render::render_resident_triangle_scene_frame_premultiplied_with_opaque_depth_direct_to_surface(
        core::slice::from_ref(&scene_draw),
        Some(draw.clear_rgba8_srgb.to_le_bytes()),
        destination,
        diagnostic_logs,
    )
    };
    let timing_rendered = crate::chronos::monotonic_nanos();
    let render_error = rendered.as_ref().err().copied();
    // Busy, bad shape, and scratch admission reject before geometry. An
    // unavailable resolve requires retired geometry and no accepted drawable writer.
    let transient_busy = matches!(render_error, Some("render-busy" | "render-storage-busy"));
    let rejected_msaa = msaa
        && matches!(
            render_error,
            Some(
                "indexed-msaa-shape"
                    | "indexed-msaa-scratch-unavailable"
                    | "indexed-msaa-resolve-unavailable"
            )
        );
    let clean_rejection = transient_busy || rejected_msaa;
    if let Some(reason) = render_error {
        if !transient_busy || diagnostic_logs {
            crate::log_warn!(target: "render";
                "vgpu-indexed: phase=renderer-return reason={} transient={} textured={} principal={:?} pipeline={} surface={} indices={} target={}x{}\n",
                reason, transient_busy, sampled_texture.is_some(), principal,
                draw.pipeline.raw(), draw.surface.raw(), draw.index_count, width, height,
            );
        }
    } else if diagnostic_logs && let Ok(result) = &rendered {
        crate::log_info!(target: "render";
            "quad-texture: phase=renderer-return complete={} completed_draws={} requested_draws={} completion_error={:?} release_present={} release_matches={} present_copy={} gpu_poll_us={} gpu_poll_iters={}\n",
            result.frame_complete, result.completed_draws, result.requested_draws,
            result.completion_error(), result.release_fence.is_some(),
            result.release_fence.is_some_and(|release| release.matches(phys, bytes)),
            result.present_copy_performed, result.gpu_poll_us, result.gpu_poll_iters,
        );
    }
    let release = ui4_indexed_target_release(&rendered, 1, phys, bytes);
    let released_mesh = if release.is_some() || clean_rejection {
        // Exact retirement or a clean rejection permits reuse of the streaming
        // allocation; other shader routes retain their existing release policy.
        draw.stream_resources
            || cached_voxy_mesh
            || crate::intel::render::release_resident_triangle_mesh(&mesh)
    } else {
        // Physical completion is ambiguous. Keep the resident geometry pinned
        // with the lost device instead of recycling storage still reachable by
        // Render0.
        false
    };
    // The buffer owns the immutable resident texture. The staged Arc pins it
    // through completion; writes and destruction invalidate only after retirement.
    let released_texture = (release.is_some() || clean_rejection)
        && (draw.retain_texture
            || draw.stream_resources
            || cached_voxy_mesh
            || figure_state.is_some()
            || sampled_texture
                .as_deref()
                .is_none_or(crate::intel::render::release_resident_sampled_texture));
    if clean_rejection && released_mesh && released_texture {
        drop(mesh);
        drop(sampled_texture);
        rollback_indexed_submission_lease(principal, device_handle, queue_handle, draw.surface);
        return Err(if transient_busy {
            VgpuError::Busy
        } else {
            VgpuError::Unsupported
        });
    }
    let Some(release) = release.filter(|_| released_mesh && released_texture) else {
        if voxy_camera.is_some() {
            crate::log_error!(target: "render";
                "voxy-wgpu: phase=failed window={} vertices={} indices={} vb_gpu=0x{:X} vb_bytes={} ib_gpu=0x{:X} ib_bytes={} args_gpu=0x{:X} storage_phys=0x{:X} storage_bytes={} first_vertex={:?}\n",
                window_id, vertex_count, index_count, mesh.vertex_gpu_addr, mesh.vertex_bytes,
                mesh.index_gpu_addr, mesh.index_bytes, mesh.indirect_args_gpu_addr,
                mesh.storage_phys, mesh.storage_bytes, first_vertex,
            );
        }
        crate::log_warn!(target: "render";
            "vgpu-indexed: phase=release-rejected renderer_error={:?} completion_error={:?} completed_draws={} requested_draws={} release_present={} release_matches={} present_copy={} mesh_released={} texture_released={} action=device-lost+retain-unretired-storage\n",
            render_error, rendered.as_ref().ok().and_then(|result| result.completion_error()),
            rendered.as_ref().map_or(0, |result| result.completed_draws),
            rendered.as_ref().map_or(0, |result| result.requested_draws),
            rendered.as_ref().is_ok_and(|result| result.release_fence.is_some()),
            rendered.as_ref().is_ok_and(|result| result.release_fence.is_some_and(|release| release.matches(phys, bytes))),
            rendered.as_ref().is_ok_and(|result| result.present_copy_performed),
            released_mesh, released_texture,
        );
        drop(mesh);
        drop(sampled_texture);
        let mut broker = BROKER.lock();
        if let Ok(device) = lookup_device_mut(&mut broker, device_handle, principal) {
            device.lost = true;
            clear_voxy_stream_lease(device, queue_handle, draw.surface);
            device.voxy_stream_quarantined |= cached_voxy_mesh;
            clear_indexed_stream_lease(device, queue_handle, draw.surface);
            device.indexed_stream.quarantined |= draw.stream_resources;
            if let Ok(queue) = lookup_queue_mut(device, queue_handle) {
                queue.in_flight = 0;
                queue.timeline.failures = queue.timeline.failures.saturating_add(1);
            }
            if let Ok(surface) = lookup_surface_mut(device, draw.surface) {
                surface.in_flight = 3;
            }
        }
        return Err(VgpuError::DeviceLost);
    };

    if let Some(frame) = voxy_diagnostic {
        // Inspect two pixels only after the exact target's render fence has
        // retired, while the synchronous caller still owns its write lease.
        let target = crate::phys::phys_to_virt(phys as usize) as *mut u8;
        let center_offset = (height as usize / 2) * pitch as usize + (width as usize / 2) * 4;
        let mut pixels = [0u32; 2];
        for (pixel, offset) in pixels.iter_mut().zip([0, center_offset]) {
            crate::intel::dma_flush(unsafe { target.add(offset) }, 4);
            *pixel = unsafe { core::ptr::read_volatile(target.add(offset).cast::<u32>()) };
        }
        crate::log_important!(target: "render";
            "voxy-wgpu: phase=retired frame={} window={} target={}x{} completed_draws=1 render_release={} corner_rgba=0x{:08X} center_rgba=0x{:08X} proof=render-fence-retired display-proof=pending-ui4-publication prepare_us={} stream_update_us={} render_us={} gpu_poll_us={} vertex_upload_bytes={} index_upload_bytes={} uptime_ms={}\n",
            frame, window_id, width, height, release.sequence(), pixels[0], pixels[1],
            timing_prepared.saturating_sub(timing_start) / 1000,
            timing_mesh.saturating_sub(timing_prepared) / 1000,
            timing_rendered.saturating_sub(timing_mesh) / 1000,
            rendered.as_ref().map_or(0, |result| result.gpu_poll_us),
            voxy_update.as_ref().map_or(0, |update| update.vertices.iter().map(|(_, bytes)| bytes.len()).sum::<usize>()),
            voxy_update.as_ref().map_or(0, |update| update.indices.iter().map(|(_, bytes)| bytes.len()).sum::<usize>()),
            crate::chronos::monotonic_nanos() / 1_000_000,
        );
    }

    // The renderer initializes a fresh attachment on the GPU, including when
    // the first operation is a draw. Publish initialization only after its fence.
    if let Some(depth) = drawable_depth.as_deref() {
        depth.mark_initialized();
    }
    let has_sampled_texture = sampled_texture.is_some();
    drop(sampled_texture);
    drop(mesh);
    let physical = require_physical();
    let mut broker = BROKER.lock();
    let device = lookup_device_mut(&mut broker, device_handle, principal)?;
    let retired_surface = (|| {
        ensure_live(device)?;
        let vm = match device.gpuvm {
            GpuVmBinding::Owned(vm) => vm,
            GpuVmBinding::Borrowed { .. } => return Err(unsupported("borrowed-gpuvm")),
        };
        let (slot, generation) = decode_handle(draw.surface.raw())?;
        let surface = device
            .surfaces
            .get_mut(slot)
            .ok_or(VgpuError::InvalidHandle)?;
        let guest_gpu = surface
            .record
            .as_ref()
            .filter(|record| surface.generation == generation && record.in_flight == 2)
            .ok_or(VgpuError::DeviceLost)?
            .gpu;
        physical?.unmap_gpuvm(vm, guest_gpu, bytes)?;
        let record = surface.record.take().expect("validated surface");
        device.memory_used = device.memory_used.saturating_sub(record.bytes);
        Ok(())
    })();
    if let Err(error) = retired_surface {
        if draw.stream_resources {
            // The render fence retired, but the surface handoff did not.
            // Keep its mapping quarantined and release the exact CPU leases.
            device.lost = true;
            clear_indexed_stream_lease(device, queue_handle, draw.surface);
            if let Ok(surface) = lookup_surface_mut(device, draw.surface) {
                surface.in_flight = 3;
            }
            if let Ok(queue) = lookup_queue_mut(device, queue_handle) {
                queue.in_flight = 0;
                queue.timeline.failures = queue.timeline.failures.saturating_add(1);
            }
        }
        return Err(error);
    }
    clear_voxy_stream_lease(device, queue_handle, draw.surface);
    clear_indexed_stream_lease(device, queue_handle, draw.surface);
    if live_skin_rows.is_some() && let Some(skin) = device.indexed_stream.live_skin.as_mut() {
        skin.report_draw();
    }
    let queue = lookup_queue_mut(device, queue_handle)?;
    queue.in_flight = 0;
    queue.timeline.submitted = queue.timeline.submitted.wrapping_add(1).max(1);
    queue.timeline.completed = queue.timeline.submitted;
    queue.timeline.last_physical_serial = release.sequence();
    let point = TimelinePoint {
        queue: queue_handle,
        value: queue.timeline.submitted,
        physical_serial: release.sequence(),
        physical_publish_sequence: release.sequence(),
    };
    drop(broker);
    if let Some(rows) = live_skin_rows {
        crate::log_important!(target: "render";
            "EmoModel live skin retired: window={} gpu_position_rows={} cpu_position_rows={} vertex_rows={} packed_bytes={:?} samples={} render_release={}\n",
            window_id, rows, if packed_skin_bytes.is_some() { vertex_count - rows } else { vertex_count },
            vertex_count, packed_skin_bytes, draw.sample_count, release.sequence());
    }
    if flat_clouds {
        let end = crate::chronos::monotonic_nanos();
        record_cloud_draw_times(
            (width, height),
            [
                timing_prepared.saturating_sub(timing_start),
                timing_mesh.saturating_sub(timing_prepared),
                timing_rendered.saturating_sub(timing_mesh),
                end.saturating_sub(timing_rendered),
                rendered
                    .as_ref()
                    .map_or(0, |r| r.gpu_poll_us.saturating_mul(1000)),
            ],
            end.saturating_sub(timing_start),
        );
    }

    if draw.stream_resources {
        static TIMINGS: crate::log_os::LogRateLimitState = crate::log_os::LogRateLimitState::new();
        if TIMINGS.observe(1, 128).should_emit() {
            let end = crate::chronos::monotonic_nanos();
            let us = |start: u64, end: u64| end.saturating_sub(start) / 1000;
            let flush_mode = match stream_mesh_timing.as_ref() {
                Some(timing) if timing.used_flushopt => "clflushopt",
                Some(_) => "clflush",
                None => "allocate",
            };
            let mesh = stream_mesh_timing.unwrap_or_default();
            let hz = u128::from(crate::time::tsc_hz());
            let tsc_us = |ticks: u64| (u128::from(ticks) * 1_000_000 / hz) as u64;
            let snapshot_other_ticks = snapshot_ticks
                .saturating_sub(snapshot_lock_ticks)
                .saturating_sub(snapshot_index_ticks)
                .saturating_sub(snapshot_vertex_ticks)
                .saturating_sub(snapshot_winding_ticks);
            crate::log_important!(target: "vgpu";
                "vgpu-indexed-stream: surface={} target={}x{} msaa={} vertices={} indices={} snapshot_us={} atlas_us={} mesh_us={} render_us={} resolve_wall_us={} retire_us={} total_us={} mesh_flush_mode={} mesh_validate_us={} mesh_copy_us={} mesh_flush_us={} mesh_copied_bytes={} mesh_flushed_bytes={} snapshot_tsc_us={} snapshot_lock_us={} snapshot_index_us={} snapshot_vertex_us={} snapshot_winding_us={} snapshot_other_us={}\n",
                window_id, width, height, draw.sample_count, vertex_count, index_count,
                us(timing_start, timing_prepared), us(timing_prepared, timing_atlas),
                us(timing_atlas, timing_mesh), us(timing_mesh, timing_rendered),
                rendered.as_ref().map_or(0, |result| result.resolve_us),
                us(timing_rendered, end), us(timing_start, end), flush_mode,
                mesh.validate_us, mesh.copy_us, mesh.flush_us, mesh.copied_bytes, mesh.flushed_bytes,
                tsc_us(snapshot_ticks), tsc_us(snapshot_lock_ticks), tsc_us(snapshot_index_ticks),
                tsc_us(snapshot_vertex_ticks), tsc_us(snapshot_winding_ticks),
                tsc_us(snapshot_other_ticks));
        }
    }

    crate::log_info!(target: "vgpu";
        "vgpu: indexed UI4 draw retired principal={:?} shader_package=fnv1a64:{:016X} pipeline={} vertex_buffer={} index_buffer={} topology={:?} indices={} target={}x{} timeline={} render_release={} path=opaque-wgpu-objects->resident-render0->ui4\n",
        principal,
        if flat_clouds {
            v::vgpu::SHADER_PACKAGE_VOXY_FLAT_CLOUD_FNV1A64
        } else if voxy_camera.is_some() {
            if has_sampled_texture {
                v::vgpu::SHADER_PACKAGE_VOXY_HEADLESS_TEXTURE_FNV1A64
            } else { v::vgpu::SHADER_PACKAGE_VOXY_HEADLESS_FNV1A64 }
        } else if has_sampled_texture {
            SHADER_PACKAGE_CLIP_POSITION3_UV_TEXTURE_FNV1A64
        } else {
            SHADER_PACKAGE_CLIP_POSITION3_RGBA_FNV1A64
        },
        draw.pipeline.raw(),
        draw.vertex_buffer.raw(),
        draw.index_buffer.raw(),
        draw.topology,
        draw.index_count,
        width,
        height,
        point.value,
        release.sequence(),
    );
    Ok(Ui4SurfaceIndexedCompletion {
        window_id,
        surface: SurfaceInfo {
            handle: draw.surface,
            bytes,
            width,
            height,
            pitch,
        },
        release,
        point,
    })
}

/// Resolve repeated WGPU `draw_indexed` calls from one render pass into the
/// resident renderer's already-batched scene path. Material meaning remains in
/// the client; the broker sees only authenticated immediate RGBA bytes and
/// bounded index ranges sharing one ordinary vertex/index binding.
pub(crate) fn submit_ui4_indexed_batch(
    principal: Principal,
    device_handle: DeviceHandle,
    queue_handle: QueueHandle,
    batch: Ui4IndexedBatchDescriptor,
) -> Result<Ui4SurfaceIndexedCompletion, VgpuError> {
    if batch.draws.is_empty()
        || batch.draws.len() > MAX_INDEXED_BATCH_DRAWS
        || batch.draws.iter().any(|draw| {
            draw.index_count == 0
                || draw.base_vertex < 0
                || !draw.topology.accepts_index_count(draw.index_count as usize)
                || draw.point_width_px > v::vgpu::MAX_INDEXED_DRAW_POINT_WIDTH_PX
                || (draw.point_width_px != 0
                    && draw.topology
                        != crate::intel::render::ResidentScenePrimitiveTopology::PointList)
                || (draw.line_width_1px
                    && draw.topology
                        != crate::intel::render::ResidentScenePrimitiveTopology::LineList)
        })
    {
        return Err(VgpuError::Unsupported);
    }
    if batch
        .draws
        .iter()
        .any(|draw| draw.topology.requires_adjacency_geometry_shader())
    {
        let adapter = require_physical()?.adapter_info();
        if !crate::intel::render::device_supports_adjacency_geometry_shader(
            adapter.device_id,
            adapter.revision_id,
        ) {
            return Err(VgpuError::Unsupported);
        }
    }
    let (window_id, phys, producer_gpu, bytes, width, height, pitch, vertices, mut indexed) = {
        let mut broker = BROKER.lock();
        let device = lookup_device_mut(&mut broker, device_handle, principal)?;
        ensure_live(device)?;
        if device.picasso_setup_in_flight {
            return Err(VgpuError::Busy);
        }
        if !device.capabilities.contains(Capabilities::RENDER)
            || !device.capabilities.contains(Capabilities::PRESENT)
        {
            return Err(VgpuError::PermissionDenied);
        }
        if device.voxy_stream_in_flight {
            return Err(VgpuError::Busy);
        }
        let pipeline = lookup_render_pipeline(device, batch.pipeline)?;
        if pipeline.epoch != device.epoch
            || pipeline.package_digest != SHADER_PACKAGE_CLIP_POSITION3_IMMEDIATE_RGBA_FNV1A64
        {
            return Err(VgpuError::InvalidHandle);
        }
        let vertex_stride = pipeline.vertex_stride as usize;
        let position_offset = pipeline.position_offset as usize;
        {
            let queue = lookup_queue_mut(device, queue_handle)?;
            if queue.class != QueueClass::Render || queue.in_flight != 0 {
                return Err(VgpuError::Busy);
            }
            queue.in_flight = 1;
        }
        let surface_epoch = device.epoch;
        let (window_id, phys, producer_gpu, bytes, width, height, pitch) = {
            let surface = lookup_surface_mut(device, batch.surface)?;
            if surface.epoch != surface_epoch || surface.in_flight != 1 {
                lookup_queue_mut(device, queue_handle)?.in_flight = 0;
                return Err(VgpuError::Busy);
            }
            surface.in_flight = 2;
            (
                surface.window_id,
                surface.phys,
                surface.producer_gpu,
                surface.bytes,
                surface.width,
                surface.height,
                surface.pitch,
            )
        };
        let copied = (|| {
            let index_record = lookup_buffer(device, batch.index_buffer)?;
            if index_record.usage & BUFFER_USAGE_INDEX == 0 {
                return Err(VgpuError::PermissionDenied);
            }
            let index_virt = match index_record.backing {
                BufferBacking::Dma { virt, .. } => virt,
                BufferBacking::GuestPages { .. } => return Err(VgpuError::Unsupported),
            };
            let mut indexed = Vec::with_capacity(batch.draws.len());
            let mut vertex_count = 0usize;
            for draw in &batch.draws {
                let first_index_bytes = (draw.first_index as usize)
                    .checked_mul(4)
                    .ok_or(VgpuError::Unsupported)?;
                let index_start = batch
                    .index_offset
                    .checked_add(first_index_bytes)
                    .ok_or(VgpuError::Unsupported)?;
                let index_bytes = (draw.index_count as usize)
                    .checked_mul(4)
                    .ok_or(VgpuError::Unsupported)?;
                let index_end = index_start
                    .checked_add(index_bytes)
                    .ok_or(VgpuError::Unsupported)?;
                if index_end > index_record.bytes {
                    return Err(VgpuError::Unsupported);
                }
                crate::intel::dma_flush(unsafe { index_virt.add(index_start) }, index_bytes);
                let raw_indices = unsafe {
                    core::slice::from_raw_parts(index_virt.add(index_start), index_bytes)
                };
                let base_vertex = draw.base_vertex as usize;
                let mut indices = Vec::with_capacity(draw.index_count as usize);
                for raw in raw_indices.chunks_exact(4) {
                    let index = u32::from_le_bytes(raw.try_into().expect("four-byte index"));
                    vertex_count = vertex_count.max(
                        base_vertex
                            .checked_add(index as usize)
                            .and_then(|index| index.checked_add(1))
                            .ok_or(VgpuError::Unsupported)?,
                    );
                    indices.push(index);
                }
                indexed.push((indices, base_vertex, draw));
            }
            if vertex_count == 0 {
                return Err(VgpuError::Unsupported);
            }
            let vertex_record = lookup_buffer(device, batch.vertex_buffer)?;
            if vertex_record.usage & BUFFER_USAGE_VERTEX == 0 {
                return Err(VgpuError::PermissionDenied);
            }
            let vertex_end = batch
                .vertex_offset
                .checked_add(
                    vertex_count
                        .checked_mul(vertex_stride)
                        .ok_or(VgpuError::Unsupported)?,
                )
                .ok_or(VgpuError::Unsupported)?;
            if vertex_end > vertex_record.bytes {
                return Err(VgpuError::Unsupported);
            }
            let vertex_virt = match vertex_record.backing {
                BufferBacking::Dma { virt, .. } => virt,
                BufferBacking::GuestPages { .. } => return Err(VgpuError::Unsupported),
            };
            crate::intel::dma_flush(
                unsafe { vertex_virt.add(batch.vertex_offset) },
                vertex_end - batch.vertex_offset,
            );
            let mut vertices = Vec::with_capacity(vertex_count);
            for vertex in 0..vertex_count {
                let start = batch.vertex_offset + vertex * vertex_stride + position_offset;
                let raw = unsafe { core::slice::from_raw_parts(vertex_virt.add(start), 12) };
                vertices.push([
                    f32::from_le_bytes(raw[0..4].try_into().unwrap()),
                    f32::from_le_bytes(raw[4..8].try_into().unwrap()),
                    f32::from_le_bytes(raw[8..12].try_into().unwrap()),
                ]);
            }
            Ok((vertices, indexed))
        })();
        let (vertices, indexed) = match copied {
            Ok(copied) => copied,
            Err(error) => {
                lookup_surface_mut(device, batch.surface)?.in_flight = 1;
                lookup_queue_mut(device, queue_handle)?.in_flight = 0;
                return Err(error);
            }
        };
        (window_id, phys, producer_gpu, bytes, width, height, pitch, vertices, indexed)
    };

    for (indices, base_vertex, draw) in &mut indexed {
        materialize_ui4_line_loop(indices, draw.topology);
        if draw.topology != crate::intel::render::ResidentScenePrimitiveTopology::TriangleList {
            continue;
        }
        for triangle in indices.chunks_exact_mut(3) {
            let a = vertices[*base_vertex + triangle[0] as usize];
            let b = vertices[*base_vertex + triangle[1] as usize];
            let c = vertices[*base_vertex + triangle[2] as usize];
            let area = (b[0] - a[0]) * (c[1] - a[1]) - (b[1] - a[1]) * (c[0] - a[0]);
            if area < 0.0 {
                triangle.swap(1, 2);
            }
        }
    }
    let destination = match crate::intel::gpgpu::GpgpuRgba8Surface::new(
        phys,
        producer_gpu,
        bytes,
        width,
        height,
        pitch,
    ) {
        Some(destination) => destination,
        None => {
            rollback_indexed_submission_lease(
                principal,
                device_handle,
                queue_handle,
                batch.surface,
            );
            return Err(VgpuError::Unsupported);
        }
    };
    let mut meshes = Vec::with_capacity(indexed.len());
    for (indices, base_vertex, draw) in &indexed {
        let local_vertex_count = indices
            .iter()
            .copied()
            .max()
            .map(|index| index as usize + 1)
            .expect("non-empty indexed batch section");
        let section_vertices = base_vertex
            .checked_add(local_vertex_count)
            .and_then(|section_end| vertices.get(*base_vertex..section_end));
        let Some(section_vertices) = section_vertices else {
            for mesh in &meshes {
                let _ = crate::intel::render::release_resident_triangle_mesh(mesh);
            }
            rollback_indexed_submission_lease(
                principal,
                device_handle,
                queue_handle,
                batch.surface,
            );
            return Err(VgpuError::Unsupported);
        };
        match crate::intel::render::create_resident_indexed_mesh(
            section_vertices,
            indices,
            draw.topology,
        ) {
            Ok(mesh) => meshes.push(mesh),
            Err(_) => {
                for mesh in &meshes {
                    let _ = crate::intel::render::release_resident_triangle_mesh(mesh);
                }
                rollback_indexed_submission_lease(
                    principal,
                    device_handle,
                    queue_handle,
                    batch.surface,
                );
                return Err(VgpuError::OutOfMemory);
            }
        }
    }
    let scene_draws: Vec<_> = meshes
        .iter()
        .zip(indexed.iter())
        .map(|(mesh, (_, _, draw))| {
            crate::intel::render::ResidentSceneDraw {
                depth_flags: None,
                mesh,
                rgba: draw.rgba8_srgb.to_le_bytes(),
                sampled_texture: None,
                fragment_contract:
                    crate::intel::render::ResidentSceneFragmentContract::ConstantRgba,
                viewport_translation_px: [0.0, 0.0],
                topology: draw.topology,
                point_width_px: draw.point_width_px,
                line_width_px: if draw.line_width_1px { 1.0 } else { 0.0 },
                clip_adjacency: false,
            }
        })
        .collect();
    // Plain line lists need no rasterized fullscreen clear triangle. Retire
    // the BCS fill before RCS reads the target; an uncertain fill must retain
    // the imported surface through the existing failed-submission path.
    let native_lines = scene_draws.iter().all(|draw|
        draw.topology == crate::intel::render::ResidentScenePrimitiveTopology::LineList);
    let clear_result = if batch.load_color {
        Ok(None)
    } else if native_lines {
        use crate::intel::gpgpu::GpgpuSubmissionOutcome;
        match crate::r::services::vcpy_service::fill_rgba8_complete(
            destination, batch.clear_rgba8_srgb,
            crate::r::services::vcpy_service::RgbaFillConsumer::Ui4,
        ) {
            GpgpuSubmissionOutcome::Complete => Ok(None),
            GpgpuSubmissionOutcome::Unavailable => Err("render-busy"),
            GpgpuSubmissionOutcome::SubmittedIncomplete => Err("line-bcs-clear-incomplete"),
        }
    } else {
        Ok(Some(batch.clear_rgba8_srgb.to_le_bytes()))
    };
    let rendered = clear_result.and_then(|clear| {
        crate::intel::render::render_resident_indexed_scene_frame_premultiplied_direct_to_surface(
            &scene_draws, clear, destination, false,
        )
    });
    let render_error = rendered.as_ref().err().copied();
    // This direct single-sample route rejects Busy before accepting geometry.
    let transient_busy = matches!(render_error, Some("render-busy" | "render-storage-busy"));
    let expected_draws = batch.draws.len();
    let release = ui4_indexed_target_release(&rendered, expected_draws, phys, bytes);
    let mut released_resources = true;
    if release.is_some() || transient_busy {
        for mesh in &meshes {
            released_resources &= crate::intel::render::release_resident_triangle_mesh(mesh);
        }
    } else {
        released_resources = false;
    }
    if transient_busy && released_resources {
        rollback_indexed_submission_lease(principal, device_handle, queue_handle, batch.surface);
        return Err(VgpuError::Busy);
    }
    let completed_draws = rendered
        .as_ref()
        .ok()
        .map_or(0, |result| result.completed_draws);
    let requested_draws = rendered
        .as_ref()
        .ok()
        .map_or(0, |result| result.requested_draws);
    let present_copy_performed = rendered
        .as_ref()
        .is_ok_and(|result| result.present_copy_performed);
    let release_present = rendered
        .as_ref()
        .is_ok_and(|result| result.release_fence.is_some());
    let release_matches = rendered.as_ref().is_ok_and(|result| {
        result
            .release_fence
            .is_some_and(|release| release.matches(phys, bytes))
    });
    let Some(release) = release.filter(|_| released_resources) else {
        crate::log_error!(target: "vgpu";
            "vgpu: indexed UI4 batch rejected stage=resident-render-completion error={} expected_draws={} completed_draws={} requested_draws={} present_copy={} release_present={} release_matches={} resources_released={} target_phys=0x{:X} target_bytes=0x{:X} action=device-lost-and-frame-quarantine\n",
            render_error.unwrap_or("none"),
            expected_draws,
            completed_draws,
            requested_draws,
            present_copy_performed as u8,
            release_present as u8,
            release_matches as u8,
            released_resources as u8,
            phys,
            bytes,
        );
        let mut broker = BROKER.lock();
        if let Ok(device) = lookup_device_mut(&mut broker, device_handle, principal) {
            device.lost = true;
            if let Ok(queue) = lookup_queue_mut(device, queue_handle) {
                queue.in_flight = 0;
                queue.timeline.failures = queue.timeline.failures.saturating_add(1);
            }
            if let Ok(surface) = lookup_surface_mut(device, batch.surface) {
                surface.in_flight = 3;
            }
        }
        return Err(VgpuError::DeviceLost);
    };

    let physical = require_physical()?;
    let mut broker = BROKER.lock();
    let device = lookup_device_mut(&mut broker, device_handle, principal)?;
    ensure_live(device)?;
    let vm = match device.gpuvm {
        GpuVmBinding::Owned(vm) => vm,
        GpuVmBinding::Borrowed { .. } => return Err(VgpuError::Unsupported),
    };
    let (slot, generation) = decode_handle(batch.surface.raw())?;
    let surface_slot = device
        .surfaces
        .get_mut(slot)
        .ok_or(VgpuError::InvalidHandle)?;
    if surface_slot.generation != generation
        || surface_slot
            .record
            .as_ref()
            .is_none_or(|record| record.in_flight != 2)
    {
        return Err(VgpuError::DeviceLost);
    }
    let guest_gpu = surface_slot.record.as_ref().expect("validated surface").gpu;
    physical.unmap_gpuvm(vm, guest_gpu, bytes)?;
    let record = surface_slot.record.take().expect("validated surface");
    device.memory_used = device.memory_used.saturating_sub(record.bytes);
    let queue = lookup_queue_mut(device, queue_handle)?;
    queue.in_flight = 0;
    queue.timeline.submitted = queue.timeline.submitted.wrapping_add(1).max(1);
    queue.timeline.completed = queue.timeline.submitted;
    queue.timeline.last_physical_serial = release.sequence();
    let point = TimelinePoint {
        queue: queue_handle,
        value: queue.timeline.submitted,
        physical_serial: release.sequence(),
        physical_publish_sequence: release.sequence(),
    };
    crate::log_info!(target: "vgpu";
        "vgpu: indexed UI4 batch retired principal={:?} shader_package=fnv1a64:{:016X} pipeline={} vertex_buffer={} index_buffer={} draws={} indices={} target={}x{} timeline={} render_release={} path=wgpu-immediates->resident-scene-batch->ui4\n",
        principal,
        SHADER_PACKAGE_CLIP_POSITION3_IMMEDIATE_RGBA_FNV1A64,
        batch.pipeline.raw(),
        batch.vertex_buffer.raw(),
        batch.index_buffer.raw(),
        expected_draws,
        batch.draws.iter().map(|draw| draw.index_count as usize).sum::<usize>(),
        width,
        height,
        point.value,
        release.sequence(),
    );
    Ok(Ui4SurfaceIndexedCompletion {
        window_id,
        surface: SurfaceInfo {
            handle: batch.surface,
            bytes,
            width,
            height,
            pitch,
        },
        release,
        point,
    })
}

/// Poll Render0's async shingle queue, advance broker timelines for every
/// retired submission, unmap completed UI4 surface leases, and finish any
/// deferred device teardowns outside `BROKER`.
pub(crate) fn reconcile_shingle_completions() {
    crate::intel::render::poll_and_pump_shingle_async();
    if PENDING_SHINGLE_BROKER_COUNT.load(Ordering::Acquire) == 0
        && DEFERRED_SHINGLE_TEARDOWN_COUNT.load(Ordering::Acquire) == 0
    {
        return;
    }
    let pixel_retired = crate::intel::render::shingle_async_completed_timeline();
    let wave_retired = crate::intel::render::shingle_async_wave_retired_timeline();
    let quarantined = crate::intel::render::shingle_async_is_quarantined();
    let physical = physical_device().filter(|device| device.ready());
    let mut detached: Vec<(usize, u32, VirtualDevice)> = Vec::new();
    let mut completed_count = 0usize;
    let mut deferred_detached = 0usize;
    {
        let mut broker = BROKER.lock();
        for (dev_slot, entry) in broker.devices.iter_mut().enumerate() {
            let Some(device) = entry.record.as_mut() else {
                continue;
            };
            if quarantined {
                let mut poisoned = false;
                for q_slot in &mut device.queues {
                    if let Some(queue) = q_slot.record.as_mut()
                        && !queue.shingle_pending.is_empty()
                    {
                        queue.timeline.failures = queue.timeline.failures.saturating_add(1);
                        poisoned = true;
                    }
                }
                if poisoned {
                    device.lost = true;
                }
                continue;
            }
            let vm = match device.gpuvm {
                GpuVmBinding::Owned(vm) => Some(vm),
                GpuVmBinding::Borrowed { .. } => None,
            };
            let mut pixel_done: Vec<PendingShingleSubmission> = Vec::new();
            let mut drained: Vec<PendingShingleSubmission> = Vec::new();
            for q_slot in &mut device.queues {
                let Some(queue) = q_slot.record.as_mut() else {
                    continue;
                };
                // Phase 1: per-slot pixel retirement (fast path, avoids HOL
                // blocking fast windows behind a slower draw in the same wave).
                for pending in &mut queue.shingle_pending {
                    if !pending.pixel_completed && pending.render_timeline <= pixel_retired {
                        pending.pixel_completed = true;
                        queue.timeline.completed =
                            queue.timeline.completed.max(pending.queue_timeline);
                        queue.timeline.last_physical_serial = pending.release_sequence;
                        pixel_done.push(*pending);
                    }
                }
                // Phase 2: full wave retirement (exact GuC saved-HEAD proved;
                // safe to unmap surface GPUVM and finalize teardown).
                while let Some(front) = queue.shingle_pending.first().copied() {
                    if front.render_timeline > wave_retired {
                        break;
                    }
                    queue.shingle_pending.remove(0);
                    if !front.pixel_completed {
                        queue.timeline.completed =
                            queue.timeline.completed.max(front.queue_timeline);
                        queue.timeline.last_physical_serial = front.release_sequence;
                        pixel_done.push(front);
                    }
                    drained.push(front);
                }
            }
            for done in pixel_done {
                if let Ok(record) = lookup_buffer_mut(device, done.slab_buffer) {
                    let slab_gen = usize::from(done.slab_generation);
                    if slab_gen < 2 && record.shingle_gen_timeline[slab_gen] <= pixel_retired {
                        record.shingle_gen_timeline[slab_gen] = 0;
                    }
                }
            }
            for done in drained {
                completed_count += 1;
                if let Ok((s_slot, s_gen)) = decode_handle(done.surface.raw())
                    && let Some(surface_slot) = device.surfaces.get_mut(s_slot)
                    && surface_slot.generation == s_gen
                    && let Some(surface) = surface_slot.record.as_ref()
                    && surface.in_flight == 2
                    && surface.shingle_retire_timeline <= wave_retired
                {
                    let guest_gpu = surface.gpu;
                    let guest_bytes = surface.bytes;
                    if let (Some(physical), Some(vm)) = (physical, vm) {
                        let _ = physical.unmap_gpuvm(vm, guest_gpu, guest_bytes);
                    }
                    let removed = surface_slot.record.take().expect("checked surface");
                    device.memory_used = device.memory_used.saturating_sub(removed.bytes);
                }
                if let Some(atlas_buffer) = done.atlas_buffer
                    && let Ok(record) = lookup_buffer_mut(device, atlas_buffer)
                    && record.shingle_atlas_timeline <= wave_retired
                {
                    record.shingle_atlas_timeline = 0;
                }
            }
            if device.pending_shingle_teardown
                && !device_has_operation_leases(device)
                && !device.lost
            {
                let taken = entry.record.take().expect("checked device");
                detached.push((dev_slot, entry.generation, taken));
                deferred_detached += 1;
            }
        }
    }
    if completed_count != 0 {
        PENDING_SHINGLE_BROKER_COUNT.fetch_sub(completed_count, Ordering::AcqRel);
    }
    if deferred_detached != 0 {
        DEFERRED_SHINGLE_TEARDOWN_COUNT.fetch_sub(deferred_detached, Ordering::AcqRel);
    }
    if let Some(physical) = physical {
        for (slot, generation, mut device) in detached {
            if destroy_device_resources(physical, &mut device).is_err() {
                device.lost = true;
                let mut broker = BROKER.lock();
                if let Some(entry) = broker
                    .devices
                    .get_mut(slot)
                    .filter(|e| e.generation == generation && e.record.is_none())
                {
                    entry.record = Some(device);
                }
            }
        }
    }
}

/// Import a dedicated shingle-slab or atlas DMA buffer into Render0's PPGTT.
/// The import is idempotent and never unmaped while a shingle queue lease can
/// still reference the returned GPUVA.
fn ensure_shingle_render_import(
    principal: Principal,
    device_handle: DeviceHandle,
    buffer_handle: BufferHandle,
    required_usage: u32,
) -> Result<(), VgpuError> {
    let need_import = {
        let mut broker = BROKER.lock();
        let device = lookup_device_mut(&mut broker, device_handle, principal)?;
        let record = lookup_buffer_mut(device, buffer_handle)?;
        if record.usage & required_usage != required_usage {
            return Err(VgpuError::PermissionDenied);
        }
        if record.render_import.is_none() {
            let BufferBacking::Dma { phys: source_phys, .. } = &record.backing else {
                return Err(VgpuError::Unsupported);
            };
            let source_phys = *source_phys;
            let record_bytes = record.bytes;
            record.in_flight = record.in_flight.saturating_add(1);
            Some((source_phys, record_bytes))
        } else {
            None
        }
    };
    let Some((source_phys, record_bytes)) = need_import else {
        return Ok(());
    };
    let imported = crate::intel::render::import_resident_render_buffer(source_phys, record_bytes);
    let (duplicate, error) = {
        let mut broker = BROKER.lock();
        match lookup_device_mut(&mut broker, device_handle, principal)
            .and_then(|device| lookup_buffer_mut(device, buffer_handle))
        {
            Ok(record) => {
                record.in_flight = record.in_flight.saturating_sub(1);
                match imported {
                    Ok(imp) => {
                        if record.render_import.is_none() {
                            record.render_import = Some(imp);
                            (None, None)
                        } else {
                            (Some(imp), None)
                        }
                    }
                    Err(_) => (None, Some(VgpuError::OutOfMemory)),
                }
            }
            Err(error) => (imported.ok(), Some(error)),
        }
    };
    if let Some(dup) = duplicate {
        let _ = crate::intel::render::release_resident_render_buffer(&dup);
    }
    match error {
        Some(error) => Err(error),
        None => Ok(()),
    }
}

/// Dedicated owner-scoped O1UI5 hardware grant. The app owns geometry and
/// frame state; the kernel validates one small descriptor and enqueues onto
/// Render0's async 16-slot ring without blocking on GPU retirement.
pub(crate) fn submit_ui4_shingle_floor_v1(
    principal: Principal,
    device_handle: DeviceHandle,
    queue_handle: QueueHandle,
    surface_handle: SurfaceHandle,
    slab_buffer: BufferHandle,
    submit: o1ui5::ShingleFloorSubmitV1,
) -> Result<Ui4SurfaceIndexedCompletion, VgpuError> {
    let enqueue_started = crate::chronos::monotonic_nanos();
    // Validate descriptor and bounds before acquiring any lock.
    submit
        .validate(o1ui5::SHINGLE_WGSL_FNV1A64)
        .map_err(|_| VgpuError::Unsupported)?;
    let slab_len = usize::try_from(submit.slab_byte_length).map_err(|_| VgpuError::Unsupported)?;
    let frame_offset = slab_len.checked_mul(2).ok_or(VgpuError::Unsupported)?;
    let required = frame_offset
        .checked_add(core::mem::size_of::<o1ui5::FramePush>())
        .ok_or(VgpuError::Unsupported)?;
    let expected_slab_offset = usize::from(submit.slab_generation)
        .checked_mul(slab_len)
        .ok_or(VgpuError::Unsupported)?;
    if submit.slab_byte_offset != expected_slab_offset as u64
        || submit.slab_byte_offset as usize > frame_offset
    {
        return Err(VgpuError::Unsupported);
    }
    let mut frame_push_bytes = [0u8; 80];
    frame_push_bytes.copy_from_slice(submit.push.as_bytes());
    let slab_gen = usize::from(submit.slab_generation);

    reconcile_shingle_completions();

    // First-frame cold path: import owner DMA slab into Render0 PPGTT outside BROKER.
    let need_import = {
        let mut broker = BROKER.lock();
        let device = lookup_device_mut(&mut broker, device_handle, principal)?;
        ensure_live(device)?;
        if !device.capabilities.contains(Capabilities::RENDER)
            || !device.capabilities.contains(Capabilities::PRESENT)
            || device.picasso_setup_in_flight
            || device.voxy_stream_in_flight
        {
            return Err(VgpuError::Busy);
        }
        let surface_epoch = device.epoch;
        let record = lookup_buffer_mut(device, slab_buffer)?;
        let required_usage = BUFFER_USAGE_MAP_WRITE | BUFFER_USAGE_STORAGE;
        if record.usage & required_usage != required_usage
            || record.epoch != surface_epoch
            || record.in_flight != 0
            || record.requested_bytes < required
        {
            return Err(VgpuError::PermissionDenied);
        }
        if record.render_import.is_none() {
            let BufferBacking::Dma { phys: source_phys, .. } = &record.backing else {
                return Err(VgpuError::Unsupported);
            };
            let source_phys = *source_phys;
            let record_bytes = record.bytes;
            record.in_flight = 1;
            Some((source_phys, record_bytes))
        } else {
            None
        }
    };
    if let Some((source_phys, record_bytes)) = need_import {
        let imported =
            crate::intel::render::import_resident_render_buffer(source_phys, record_bytes);
        let duplicate = {
            let mut broker = BROKER.lock();
            if let Ok(device) = lookup_device_mut(&mut broker, device_handle, principal)
                && let Ok(record) = lookup_buffer_mut(device, slab_buffer)
            {
                if record.in_flight == 1 {
                    record.in_flight = 0;
                }
                match imported {
                    Ok(imp) => {
                        if record.render_import.is_none() {
                            record.render_import = Some(imp);
                            None
                        } else {
                            Some(imp)
                        }
                    }
                    Err(_) => {
                        return Err(VgpuError::OutOfMemory);
                    }
                }
            } else {
                imported.ok()
            }
        };
        if let Some(dup) = duplicate {
            let _ = crate::intel::render::release_resident_render_buffer(&dup);
        }
    }

    let retired = crate::intel::render::shingle_async_completed_timeline();
    let (
        window_id,
        phys,
        producer_gpu,
        bytes,
        width,
        height,
        pitch,
        slab_gpu,
    ) = {
        let mut broker = BROKER.lock();
        let device = lookup_device_mut(&mut broker, device_handle, principal)?;
        let prepared = (|| -> Result<_, VgpuError> {
            ensure_live(device)?;
            if !device.capabilities.contains(Capabilities::RENDER)
                || !device.capabilities.contains(Capabilities::PRESENT)
                || device.picasso_setup_in_flight
                || device.voxy_stream_in_flight
            {
                return Err(VgpuError::Busy);
            }
            {
                let queue = lookup_queue_mut(device, queue_handle)?;
                if queue.class != QueueClass::Render
                    || queue.in_flight != 0
                    || queue.shingle_pending.len() >= MAX_SHINGLE_QUEUE_INFLIGHT
                {
                    return Err(VgpuError::Busy);
                }
            }
            let surface_epoch = device.epoch;
            let (window_id, phys, producer_gpu, bytes, width, height, pitch) = {
                let surface = lookup_surface_mut(device, surface_handle)?;
                if surface.epoch != surface_epoch || surface.in_flight != 1 {
                    return Err(VgpuError::Busy);
                }
                surface.in_flight = 2;
                (
                    surface.window_id,
                    surface.phys,
                    surface.producer_gpu,
                    surface.bytes,
                    surface.width,
                    surface.height,
                    surface.pitch,
                )
            };

            let record = lookup_buffer_mut(device, slab_buffer)?;
            let required_usage = BUFFER_USAGE_MAP_WRITE | BUFFER_USAGE_STORAGE;
            if record.usage & required_usage != required_usage
                || record.epoch != surface_epoch
                || record.in_flight != 0
                || record.requested_bytes < required
            {
                return Err(VgpuError::PermissionDenied);
            }
            if record.shingle_gen_timeline[slab_gen] > retired {
                return Err(VgpuError::Busy);
            }
            let BufferBacking::Dma { virt, .. } = &record.backing else {
                return Err(VgpuError::Unsupported);
            };
            crate::intel::dma_flush(unsafe { virt.add(frame_offset) }, 80);
            let frame_bytes =
                unsafe { core::slice::from_raw_parts(virt.add(frame_offset), 80) };
            if frame_bytes != &frame_push_bytes {
                return Err(VgpuError::Unsupported);
            }
            let base = record
                .render_import
                .as_ref()
                .ok_or(VgpuError::OutOfMemory)?
                .gpu_base();
            let slab_gpu = base
                .checked_add(submit.slab_byte_offset)
                .ok_or(VgpuError::Unsupported)?;
            Ok((
                window_id, phys, producer_gpu, bytes, width, height, pitch, slab_gpu,
            ))
        })();
        if prepared.is_err() {
            rollback_shingle_device_leases(device, queue_handle, surface_handle, slab_buffer);
        }
        prepared
    }?;

    let destination = crate::intel::gpgpu::GpgpuRgba8Surface::new(
        phys,
        producer_gpu,
        bytes,
        width,
        height,
        pitch,
    )
    .ok_or_else(|| {
        rollback_shingle_submission_lease(
            principal,
            device_handle,
            queue_handle,
            surface_handle,
            slab_buffer,
        );
        VgpuError::Unsupported
    })?;

    let async_sub = match crate::intel::render::submit_shingle_floor_async(
        slab_gpu,
        &frame_push_bytes,
        submit.active_count,
        [10, 11, 14, 255],
        destination,
    ) {
        Ok(sub) => sub,
        Err("render-busy" | "render-storage-busy") => {
            rollback_shingle_submission_lease(
                principal,
                device_handle,
                queue_handle,
                surface_handle,
                slab_buffer,
            );
            return Err(VgpuError::Busy);
        }
        Err("render-quarantined") => {
            let mut broker = BROKER.lock();
            if let Ok(device) = lookup_device_mut(&mut broker, device_handle, principal) {
                device.lost = true;
                if let Ok(queue) = lookup_queue_mut(device, queue_handle) {
                    queue.timeline.failures = queue.timeline.failures.saturating_add(1);
                }
                if let Ok(surface) = lookup_surface_mut(device, surface_handle) {
                    surface.in_flight = 3;
                }
            }
            return Err(VgpuError::DeviceLost);
        }
        Err(reason) => {
            let enqueue_us =
                crate::chronos::monotonic_nanos().saturating_sub(enqueue_started) / 1_000;
            crate::log_error!(target: "vgpu";
                "vgpu: shingle floor rejected stage=async-enqueue error={} expected_draws=1 completed_draws=0 enqueue_us={} target_phys=0x{:X} target_bytes=0x{:X} action=lease-rollback-no-gpu-submission\n",
                reason,
                enqueue_us,
                phys,
                bytes,
            );
            rollback_shingle_submission_lease(
                principal,
                device_handle,
                queue_handle,
                surface_handle,
                slab_buffer,
            );
            return Err(VgpuError::Unsupported);
        }
    };

    let point = {
        let mut broker = BROKER.lock();
        let device = lookup_device_mut(&mut broker, device_handle, principal)?;
        ensure_live(device)?;
        if let Ok(record) = lookup_buffer_mut(device, slab_buffer) {
            record.shingle_gen_bytes = slab_len;
            record.shingle_gen_timeline[slab_gen] = async_sub.timeline;
        }
        if let Ok(surface) = lookup_surface_mut(device, surface_handle) {
            surface.shingle_retire_timeline = async_sub.timeline;
        }
        let queue = lookup_queue_mut(device, queue_handle)?;
        queue.timeline.submitted = queue.timeline.submitted.wrapping_add(1).max(1);
        let queue_timeline = queue.timeline.submitted;
        queue.shingle_pending.push(PendingShingleSubmission {
            queue_timeline,
            render_timeline: async_sub.timeline,
            release_sequence: async_sub.release.sequence(),
            surface: surface_handle,
            slab_buffer,
            atlas_buffer: None,
            slab_generation: submit.slab_generation,
            pixel_completed: false,
        });
        PENDING_SHINGLE_BROKER_COUNT.fetch_add(1, Ordering::AcqRel);
        TimelinePoint {
            queue: queue_handle,
            value: queue_timeline,
            physical_serial: async_sub.release.sequence(),
            physical_publish_sequence: async_sub.release.sequence(),
        }
    };
    let enqueue_us = crate::chronos::monotonic_nanos().saturating_sub(enqueue_started) / 1_000;
    crate::log_rate_limited!(
        target: "vgpu";
        level: crate::log_os::LogLevel::Info;
        first: 8;
        every: 60;
        "vgpu: shingle floor enqueued principal={:?} owner=Blueprint pkg=fnv1a64:{:016X} gen={} phys=0x{:X} active={}/{} verts={} inst=1 draws=1 buffer={} target={}x{} timeline={} render_timeline={} render_release={} qdepth={} enqueue_us={} path=o1ui5-shingle-floor->async-render0->ui4\n",
        principal,
        o1ui5::SHINGLE_WGSL_FNV1A64,
        submit.slab_generation,
        slab_gpu,
        submit.active_count,
        submit.capacity,
        submit.active_count.saturating_mul(6),
        slab_buffer.raw(),
        width,
        height,
        point.value,
        async_sub.timeline,
        async_sub.release.sequence(),
        async_sub.queue_depth,
        enqueue_us,
    );
    Ok(Ui4SurfaceIndexedCompletion {
        window_id,
        surface: SurfaceInfo {
            handle: surface_handle,
            bytes,
            width,
            height,
            pitch,
        },
        release: async_sub.release,
        point,
    })
}

/// Owner-scoped O1UI5 V2 hardware grant with an optional linear RGBA8 page
/// atlas. The kernel validates the same slab contract as V1 plus the atlas
/// buffer bounds, imports both buffers into Render0, and enqueues onto the
/// same async 16-slot ring.
pub(crate) fn submit_ui4_shingle_floor_v2(
    principal: Principal,
    device_handle: DeviceHandle,
    queue_handle: QueueHandle,
    surface_handle: SurfaceHandle,
    slab_buffer: BufferHandle,
    atlas_buffer: Option<BufferHandle>,
    submit: o1ui5::ShingleFloorSubmitV2,
) -> Result<Ui4SurfaceIndexedCompletion, VgpuError> {
    let enqueue_started = crate::chronos::monotonic_nanos();
    submit
        .validate(o1ui5::SHINGLE_V2_WGSL_FNV1A64)
        .map_err(|_| VgpuError::Unsupported)?;
    let slab_len = usize::try_from(submit.slab_byte_length).map_err(|_| VgpuError::Unsupported)?;
    let frame_offset = slab_len.checked_mul(2).ok_or(VgpuError::Unsupported)?;
    let required = frame_offset
        .checked_add(core::mem::size_of::<o1ui5::FramePushV2>())
        .ok_or(VgpuError::Unsupported)?;
    let expected_slab_offset = usize::from(submit.slab_generation)
        .checked_mul(slab_len)
        .ok_or(VgpuError::Unsupported)?;
    if submit.slab_byte_offset != expected_slab_offset as u64
        || submit.slab_byte_offset as usize > frame_offset
    {
        return Err(VgpuError::Unsupported);
    }
    let mut frame_push_bytes = [0u8; 96];
    frame_push_bytes.copy_from_slice(submit.push.as_bytes());
    let slab_gen = usize::from(submit.slab_generation);

    let has_atlas = submit.push.atlas_page_count != 0;
    let atlas_buffer = if has_atlas {
        Some(atlas_buffer.ok_or(VgpuError::Unsupported)?)
    } else {
        if atlas_buffer.is_some() {
            return Err(VgpuError::Unsupported);
        }
        None
    };
    let atlas_byte_offset =
        usize::try_from(submit.atlas_byte_offset).map_err(|_| VgpuError::Unsupported)?;
    let atlas_byte_length =
        usize::try_from(submit.atlas_byte_length).map_err(|_| VgpuError::Unsupported)?;
    let atlas_byte_len =
        u32::try_from(atlas_byte_length).map_err(|_| VgpuError::Unsupported)?;

    reconcile_shingle_completions();

    ensure_shingle_render_import(
        principal,
        device_handle,
        slab_buffer,
        BUFFER_USAGE_MAP_WRITE | BUFFER_USAGE_STORAGE,
    )?;
    if let Some(atlas_buffer) = atlas_buffer {
        ensure_shingle_render_import(
            principal,
            device_handle,
            atlas_buffer,
            BUFFER_USAGE_MAP_WRITE | BUFFER_USAGE_STORAGE,
        )?;
    }

    let retired = crate::intel::render::shingle_async_completed_timeline();
    let (
        window_id,
        phys,
        producer_gpu,
        bytes,
        width,
        height,
        pitch,
        slab_gpu,
        atlas_gpu,
    ) = {
        let mut broker = BROKER.lock();
        let device = lookup_device_mut(&mut broker, device_handle, principal)?;
        let prepared = (|| -> Result<_, VgpuError> {
            ensure_live(device)?;
            if !device.capabilities.contains(Capabilities::RENDER)
                || !device.capabilities.contains(Capabilities::PRESENT)
                || device.picasso_setup_in_flight
                || device.voxy_stream_in_flight
            {
                return Err(VgpuError::Busy);
            }
            {
                let queue = lookup_queue_mut(device, queue_handle)?;
                if queue.class != QueueClass::Render
                    || queue.in_flight != 0
                    || queue.shingle_pending.len() >= MAX_SHINGLE_QUEUE_INFLIGHT
                {
                    return Err(VgpuError::Busy);
                }
            }
            let surface_epoch = device.epoch;
            let (window_id, phys, producer_gpu, bytes, width, height, pitch) = {
                let surface = lookup_surface_mut(device, surface_handle)?;
                if surface.epoch != surface_epoch || surface.in_flight != 1 {
                    return Err(VgpuError::Busy);
                }
                surface.in_flight = 2;
                (
                    surface.window_id,
                    surface.phys,
                    surface.producer_gpu,
                    surface.bytes,
                    surface.width,
                    surface.height,
                    surface.pitch,
                )
            };

            let required_usage = BUFFER_USAGE_MAP_WRITE | BUFFER_USAGE_STORAGE;
            let record = lookup_buffer_mut(device, slab_buffer)?;
            if record.usage & required_usage != required_usage
                || record.epoch != surface_epoch
                || record.in_flight != 0
                || record.requested_bytes < required
            {
                return Err(VgpuError::PermissionDenied);
            }
            if record.shingle_gen_timeline[slab_gen] > retired {
                return Err(VgpuError::Busy);
            }
            let BufferBacking::Dma { virt, .. } = &record.backing else {
                return Err(VgpuError::Unsupported);
            };
            crate::intel::dma_flush(unsafe { virt.add(frame_offset) }, 96);
            let frame_bytes =
                unsafe { core::slice::from_raw_parts(virt.add(frame_offset), 96) };
            if frame_bytes != &frame_push_bytes {
                return Err(VgpuError::Unsupported);
            }
            let base = record
                .render_import
                .as_ref()
                .ok_or(VgpuError::OutOfMemory)?
                .gpu_base();
            let slab_gpu = base
                .checked_add(submit.slab_byte_offset)
                .ok_or(VgpuError::Unsupported)?;

            let atlas_gpu = if let Some(atlas_buffer) = atlas_buffer {
                let atlas_record = lookup_buffer(device, atlas_buffer)?;
                if atlas_record.usage & required_usage != required_usage
                    || atlas_record.epoch != surface_epoch
                    || atlas_record.in_flight != 0
                {
                    return Err(VgpuError::PermissionDenied);
                }
                let atlas_end = atlas_byte_offset
                    .checked_add(atlas_byte_length)
                    .ok_or(VgpuError::Unsupported)?;
                if atlas_record.requested_bytes < atlas_end {
                    return Err(VgpuError::PermissionDenied);
                }
                let atlas_base = atlas_record
                    .render_import
                    .as_ref()
                    .ok_or(VgpuError::OutOfMemory)?
                    .gpu_base();
                atlas_base
                    .checked_add(submit.atlas_byte_offset)
                    .ok_or(VgpuError::Unsupported)?
            } else {
                0
            };
            Ok((
                window_id, phys, producer_gpu, bytes, width, height, pitch, slab_gpu, atlas_gpu,
            ))
        })();
        if prepared.is_err() {
            rollback_shingle_device_leases(device, queue_handle, surface_handle, slab_buffer);
        }
        prepared
    }?;

    let destination = crate::intel::gpgpu::GpgpuRgba8Surface::new(
        phys,
        producer_gpu,
        bytes,
        width,
        height,
        pitch,
    )
    .ok_or_else(|| {
        rollback_shingle_submission_lease(
            principal,
            device_handle,
            queue_handle,
            surface_handle,
            slab_buffer,
        );
        VgpuError::Unsupported
    })?;

    let async_sub = match crate::intel::render::submit_shingle_floor_async_v2(
        slab_gpu,
        &frame_push_bytes,
        atlas_gpu,
        atlas_byte_len,
        submit.active_count,
        [10, 11, 14, 255],
        destination,
    ) {
        Ok(sub) => sub,
        Err("render-busy" | "render-storage-busy") => {
            rollback_shingle_submission_lease(
                principal,
                device_handle,
                queue_handle,
                surface_handle,
                slab_buffer,
            );
            return Err(VgpuError::Busy);
        }
        Err("render-quarantined") => {
            let mut broker = BROKER.lock();
            if let Ok(device) = lookup_device_mut(&mut broker, device_handle, principal) {
                device.lost = true;
                if let Ok(queue) = lookup_queue_mut(device, queue_handle) {
                    queue.timeline.failures = queue.timeline.failures.saturating_add(1);
                }
                if let Ok(surface) = lookup_surface_mut(device, surface_handle) {
                    surface.in_flight = 3;
                }
            }
            return Err(VgpuError::DeviceLost);
        }
        Err(reason) => {
            let enqueue_us =
                crate::chronos::monotonic_nanos().saturating_sub(enqueue_started) / 1_000;
            crate::log_error!(target: "vgpu";
                "vgpu: shingle floor v2 rejected stage=async-enqueue error={} expected_draws=1 completed_draws=0 enqueue_us={} target_phys=0x{:X} target_bytes=0x{:X} action=lease-rollback-no-gpu-submission\n",
                reason,
                enqueue_us,
                phys,
                bytes,
            );
            rollback_shingle_submission_lease(
                principal,
                device_handle,
                queue_handle,
                surface_handle,
                slab_buffer,
            );
            return Err(VgpuError::Unsupported);
        }
    };

    let point = {
        let mut broker = BROKER.lock();
        let device = lookup_device_mut(&mut broker, device_handle, principal)?;
        ensure_live(device)?;
        if let Ok(record) = lookup_buffer_mut(device, slab_buffer) {
            record.shingle_gen_bytes = slab_len;
            record.shingle_gen_timeline[slab_gen] = async_sub.timeline;
        }
        if let Some(atlas_buffer) = atlas_buffer
            && let Ok(record) = lookup_buffer_mut(device, atlas_buffer)
        {
            record.shingle_atlas_timeline = record.shingle_atlas_timeline.max(async_sub.timeline);
        }
        if let Ok(surface) = lookup_surface_mut(device, surface_handle) {
            surface.shingle_retire_timeline = async_sub.timeline;
        }
        let queue = lookup_queue_mut(device, queue_handle)?;
        queue.timeline.submitted = queue.timeline.submitted.wrapping_add(1).max(1);
        let queue_timeline = queue.timeline.submitted;
        queue.shingle_pending.push(PendingShingleSubmission {
            queue_timeline,
            render_timeline: async_sub.timeline,
            release_sequence: async_sub.release.sequence(),
            surface: surface_handle,
            slab_buffer,
            atlas_buffer,
            slab_generation: submit.slab_generation,
            pixel_completed: false,
        });
        PENDING_SHINGLE_BROKER_COUNT.fetch_add(1, Ordering::AcqRel);
        TimelinePoint {
            queue: queue_handle,
            value: queue_timeline,
            physical_serial: async_sub.release.sequence(),
            physical_publish_sequence: async_sub.release.sequence(),
        }
    };
    let enqueue_us = crate::chronos::monotonic_nanos().saturating_sub(enqueue_started) / 1_000;
    crate::log_rate_limited!(
        target: "vgpu";
        level: crate::log_os::LogLevel::Info;
        first: 8;
        every: 60;
        "vgpu: shingle floor v2 enqueued principal={:?} owner=Blueprint pkg=fnv1a64:{:016X} gen={} phys=0x{:X} active={}/{} verts={} inst=1 draws=1 buffer={} atlas={} atlas_bytes={} target={}x{} timeline={} render_timeline={} render_release={} qdepth={} enqueue_us={} path=o1ui5-shingle-floor-v2->async-render0->ui4\n",
        principal,
        o1ui5::SHINGLE_V2_WGSL_FNV1A64,
        submit.slab_generation,
        slab_gpu,
        submit.active_count,
        submit.capacity,
        submit.active_count.saturating_mul(6),
        slab_buffer.raw(),
        atlas_buffer.map_or(0, |buffer| buffer.raw()),
        atlas_byte_len,
        width,
        height,
        point.value,
        async_sub.timeline,
        async_sub.release.sequence(),
        async_sub.queue_depth,
        enqueue_us,
    );
    Ok(Ui4SurfaceIndexedCompletion {
        window_id,
        surface: SurfaceInfo {
            handle: surface_handle,
            bytes,
            width,
            height,
            pitch,
        },
        release: async_sub.release,
        point,
    })
}

fn copy_retained_static_vertices(
    device: &VirtualDevice,
    vertex_buffer: BufferHandle,
    vertex_offset: u64,
    draws: &[v::vgpu::IndexedBatchDrawV2],
    vertex_counts: &[u32],
) -> Result<Vec<Vec<[f32; 3]>>, VgpuError> {
    if draws.len() != vertex_counts.len() {
        return Err(VgpuError::DeviceLost);
    }
    // Textured-only retained frames have no static buffers, including when
    // refreshing an empty cached static geometry after a revision change.
    if draws.is_empty() {
        return Ok(Vec::new());
    }
    let vertex_record = lookup_buffer(device, vertex_buffer)?;
    if vertex_record.usage & BUFFER_USAGE_VERTEX == 0 {
        return Err(VgpuError::PermissionDenied);
    }
    let vertex_virt = match vertex_record.backing {
        BufferBacking::Dma { virt, .. } => virt,
        BufferBacking::GuestPages { .. } => return Err(VgpuError::Unsupported),
    };
    let vertex_offset = usize::try_from(vertex_offset).map_err(|_| VgpuError::Unsupported)?;
    let mut parts = Vec::with_capacity(draws.len());
    for (draw, &vertex_count) in draws.iter().zip(vertex_counts) {
        let base = usize::try_from(draw.base_vertex).map_err(|_| VgpuError::Unsupported)?;
        let count = usize::try_from(vertex_count).map_err(|_| VgpuError::Unsupported)?;
        let vertex_start = vertex_offset
            .checked_add(base.checked_mul(12).ok_or(VgpuError::Unsupported)?)
            .ok_or(VgpuError::Unsupported)?;
        let vertex_bytes = count.checked_mul(12).ok_or(VgpuError::Unsupported)?;
        if vertex_start
            .checked_add(vertex_bytes)
            .is_none_or(|end| end > vertex_record.bytes)
        {
            return Err(VgpuError::Unsupported);
        }
        crate::intel::dma_flush(unsafe { vertex_virt.add(vertex_start) }, vertex_bytes);
        let mut vertices = Vec::with_capacity(count);
        for vertex in 0..count {
            let start = vertex_start + vertex * 12;
            let raw = unsafe { core::slice::from_raw_parts(vertex_virt.add(start), 12) };
            let point = [
                f32::from_le_bytes(raw[0..4].try_into().unwrap()),
                f32::from_le_bytes(raw[4..8].try_into().unwrap()),
                f32::from_le_bytes(raw[8..12].try_into().unwrap()),
            ];
            if point.iter().any(|component| !component.is_finite()) {
                return Err(VgpuError::Unsupported);
            }
            vertices.push(point);
        }
        parts.push(vertices);
    }
    Ok(parts)
}

fn retained_static_line_index_count_valid(count: u32) -> bool {
    count > 0 && count <= 128 && count % 2 == 0
}

fn copy_retained_static_parts(
    device: &VirtualDevice,
    vertex_buffer: BufferHandle,
    index_buffer: BufferHandle,
    vertex_offset: u64,
    index_offset: u64,
    draws: &[v::vgpu::IndexedBatchDrawV2],
) -> Result<Vec<(Vec<[f32; 3]>, Vec<u32>)>, VgpuError> {
    // No static draws means no index/vertex buffer contract to resolve. The
    // independently textured frame API intentionally leaves both handles zero.
    if draws.is_empty() {
        return Ok(Vec::new());
    }
    let index_record = lookup_buffer(device, index_buffer)?;
    if index_record.usage & BUFFER_USAGE_INDEX == 0 {
        return Err(VgpuError::PermissionDenied);
    }
    let index_virt = match index_record.backing {
        BufferBacking::Dma { virt, .. } => virt,
        BufferBacking::GuestPages { .. } => return Err(VgpuError::Unsupported),
    };
    let index_offset = usize::try_from(index_offset).map_err(|_| VgpuError::Unsupported)?;
    let mut indices = Vec::with_capacity(draws.len());
    let mut vertex_counts = Vec::with_capacity(draws.len());
    for draw in draws {
        if !retained_static_line_index_count_valid(draw.index_count) {
            return Err(VgpuError::Unsupported);
        }
        let index_start = index_offset
            .checked_add(
                usize::try_from(draw.first_index)
                    .map_err(|_| VgpuError::Unsupported)?
                    .checked_mul(4)
                    .ok_or(VgpuError::Unsupported)?,
            )
            .ok_or(VgpuError::Unsupported)?;
        let index_bytes = draw.index_count as usize * 4; // admission bounds this to 128 indices
        let index_end = index_start
            .checked_add(index_bytes)
            .ok_or(VgpuError::Unsupported)?;
        if index_end > index_record.bytes {
            return Err(VgpuError::Unsupported);
        }
        crate::intel::dma_flush(unsafe { index_virt.add(index_start) }, index_bytes);
        let raw = unsafe { core::slice::from_raw_parts(index_virt.add(index_start), index_bytes) };
        let part: Vec<u32> = raw
            .chunks_exact(4)
            .map(|v| u32::from_le_bytes(v.try_into().unwrap()))
            .collect();
        vertex_counts.push(
            part.iter()
                .copied()
                .max()
                .unwrap()
                .checked_add(1)
                .ok_or(VgpuError::Unsupported)?,
        );
        indices.push(part);
    }
    let vertices =
        copy_retained_static_vertices(device, vertex_buffer, vertex_offset, draws, &vertex_counts)?;
    Ok(vertices.into_iter().zip(indices).collect())
}

/// Validate the V3 extension before reading an owner-scoped seed buffer.
fn retained_scene_descriptor_valid(scene: &v::vgpu::RetainedFrameSubmitV3) -> bool {
    scene.seed_buffer != 0
        && scene.seed_count != 0
        && scene.seed_count as usize <= v::vgpu::MAX_RETAINED_SCENE_INSTANCES
        && scene.seed_offset % 4 == 0
        && scene
            .seed_offset
            .checked_add(u64::from(scene.seed_count) * 64)
            .is_some()
        && scene.draw_count != 0
        && scene.draw_count as usize <= v::vgpu::MAX_RETAINED_SCENE_DRAWS
        && scene.reserved == [0; 2]
        && scene.frame.frame.seed_count == 0
        && scene
            .frame
            .frame
            .seeds
            .iter()
            .all(|seed| *seed == v::vgpu::RetainedTransformSeed::default())
        && scene.draws[scene.draw_count as usize..]
            .iter()
            .all(|draw| *draw == v::vgpu::RetainedDrawRange::default())
}

fn decode_retained_scene_seeds(bytes: &[u8]) -> Option<Vec<v::vgpu::RetainedTransformSeed>> {
    if bytes.is_empty()
        || bytes.len() % 64 != 0
        || bytes.len() / 64 > v::vgpu::MAX_RETAINED_SCENE_INSTANCES
    {
        return None;
    }
    bytes
        .chunks_exact(64)
        .map(|row| {
            let word = |offset| u32::from_le_bytes(row[offset..offset + 4].try_into().unwrap());
            let fields: [f32; 14] = core::array::from_fn(|i| f32::from_bits(word(i * 4)));
            let quaternion_length_squared: f32 = fields[6..10].iter().map(|v| v * v).sum();
            // Match the flat GPU materializer's admission. A skipped row
            // would otherwise leave a stale compacted slot in a live draw.
            if fields.iter().any(|v| !v.is_finite())
                || fields[3..6].iter().any(|v| *v < 0.0)
                || fields[10] < 0.0
                || !quaternion_length_squared.is_finite()
                || quaternion_length_squared <= 1.0e-12
            {
                return None;
            }
            Some(v::vgpu::RetainedTransformSeed {
                translation: fields[0..3].try_into().unwrap(),
                scale: fields[3..6].try_into().unwrap(),
                rotation: fields[6..10].try_into().unwrap(),
                local_radius: fields[10],
                previous_translation: fields[11..14].try_into().unwrap(),
                draw_group: word(56),
                flags: word(60),
            })
        })
        .collect()
}

/// Pins the companion mesh until the shared surface submission retires (or fails).
struct RetainedCubeLease {
    principal: Principal,
    device: DeviceHandle,
    mesh: RetainedMeshHandle,
    resident: Arc<crate::intel::render::ResidentChurnForward>,
}
impl Drop for RetainedCubeLease {
    fn drop(&mut self) {
        let mut broker = BROKER.lock();
        if let Ok(device) = lookup_device_mut(&mut broker, self.device, self.principal) {
            if let Ok(mesh) = lookup_retained_mesh_mut(device, self.mesh) {
                mesh.in_flight = 0;
            }
        }
    }
}
fn retained_cube_descriptor_valid(primary: u64, draw: &v::vgpu::RetainedCubeDraw) -> bool {
    draw.mesh != 0
        && draw.mesh != primary
        && draw.seed_buffer != 0
        && draw.reserved == 0
        && draw.seed_count != 0
        && draw.seed_count as usize <= v::vgpu::MAX_RETAINED_SCENE_INSTANCES
        && draw.seed_offset % 4 == 0
        && draw
            .seed_offset
            .checked_add(u64::from(draw.seed_count) * 64)
            .is_some()
}
fn acquire_retained_cube_draw(
    principal: Principal,
    device_handle: DeviceHandle,
    primary: RetainedMeshHandle,
    camera: &v::vgpu::RetainedCamera,
    draw: v::vgpu::RetainedCubeDraw,
) -> Result<RetainedCubeLease, VgpuError> {
    if !retained_cube_descriptor_valid(primary.raw(), &draw) {
        return Err(VgpuError::Unsupported);
    }
    let offset = usize::try_from(draw.seed_offset).map_err(|_| VgpuError::Unsupported)?;
    let mut bytes = alloc::vec![0u8; draw.seed_count as usize*64];
    read_buffer(
        principal,
        device_handle,
        BufferHandle::from_raw(draw.seed_buffer),
        offset,
        &mut bytes,
    )?;
    let seeds = decode_retained_scene_seeds(&bytes).ok_or(VgpuError::Unsupported)?;
    if seeds.iter().any(|seed| seed.draw_group > 1) {
        return Err(VgpuError::Unsupported);
    }
    let groups = if seeds.iter().any(|seed| seed.draw_group == 1) {
        2
    } else {
        1
    };
    let ranges = [v::vgpu::RetainedDrawRange {
        first_index: 0,
        index_count: 44,
    }; 2];
    let mesh = RetainedMeshHandle::from_raw(draw.mesh);
    let resident = {
        let mut broker = BROKER.lock();
        let device = lookup_device_mut(&mut broker, device_handle, principal)?;
        ensure_live(device)?;
        let epoch = device.epoch;
        let primary = lookup_retained_mesh_mut(device, primary)?;
        if primary.epoch != epoch || primary.in_flight != 0 || !primary.resident.pbr_material() {
            return Err(VgpuError::Unsupported);
        }
        let carrier = primary.carrier;
        let record = lookup_retained_mesh_mut(device, mesh)?;
        if record.epoch != epoch || record.carrier != carrier || record.in_flight != 0 {
            return Err(VgpuError::Busy);
        }
        if record.resident.topology()
            != crate::intel::render::ResidentScenePrimitiveTopology::CubePatchList1
        {
            return Err(VgpuError::Unsupported);
        }
        record.in_flight = 1;
        Arc::clone(&record.resident)
    };
    let lease = RetainedCubeLease {
        principal,
        device: device_handle,
        mesh,
        resident,
    };
    crate::intel::render::update_resident_picasso_retained_transform_seeds(
        &lease.resident,
        camera,
        &seeds,
        Some(&ranges[..groups]),
    )
    .map_err(|_| VgpuError::Unsupported)?;
    Ok(lease)
}

fn retained_textured_descriptor_valid(textured: &v::vgpu::RetainedTexturedFrameV1) -> bool {
    let frame = &textured.frame;
    let count = frame.seed_count as usize;
    count > 0
        && count <= 4
        && frame.static_draw_count == 0
        && frame.material == v::vgpu::RetainedMaterial::default()
        && textured.textures[..count].iter().all(|id| *id != 0)
        && textured.textures[count..].iter().all(|id| *id == 0)
        && textured.ranges[..count].iter().all(|r| {
            r.index_count > 0
                && r.index_count % 3 == 0
                && r.first_index.checked_add(r.index_count).is_some()
        })
        && textured.ranges[count..]
            .iter()
            .all(|r| *r == v::vgpu::RetainedDrawRange::default())
}

/// Execute Picasso's retained mesh and its untransformed static primitives in
/// one Render submission. Dynamic input is compact TRS seeds plus any
/// explicitly revised static positions; matrices, compaction, indirect draw
/// records, topology, and resident mappings remain GPU/kernel owned.
pub(crate) fn submit_ui4_retained_frame(
    principal: Principal,
    owner: crate::ui4::WindowOwner,
    device_handle: DeviceHandle,
    queue_handle: QueueHandle,
    submit: v::vgpu::RetainedFrameSubmit,
    material_parameters: Option<v::vgpu::RetainedMaterialParameters>,
    scene: Option<v::vgpu::RetainedFrameSubmitV3>,
    cubes: Option<v::vgpu::RetainedCubeDraw>,
    textured: Option<v::vgpu::RetainedTexturedFrameV1>,
) -> Result<Ui4SurfaceRetainedCompletion, VgpuError> {
    let mut submit = submit;
    let mut group_textures = Vec::new();
    if let Some(textured) = textured {
        let count = submit.seed_count as usize;
        if !retained_textured_descriptor_valid(&textured)
            || scene.is_some()
            || cubes.is_some()
            || material_parameters.is_some()
        {
            return Err(VgpuError::Unsupported);
        }
        for &id in &textured.textures[..count] {
            group_textures.push(resolve_retained_texture(
                principal,
                device_handle,
                RetainedTextureHandle::from_raw(id),
            )?);
        }
        submit.material.textures[0] = textured.textures[0];
    }
    let (mut seeds, mut draw_ranges) = if let Some(scene) = scene {
        if !retained_scene_descriptor_valid(&scene) {
            return Err(VgpuError::Unsupported);
        }
        let bytes_len = scene.seed_count as usize * 64;
        let offset = usize::try_from(scene.seed_offset).map_err(|_| VgpuError::Unsupported)?;
        let mut bytes = alloc::vec![0u8; bytes_len];
        read_buffer(
            principal,
            device_handle,
            BufferHandle::from_raw(scene.seed_buffer),
            offset,
            &mut bytes,
        )?;
        let seeds = decode_retained_scene_seeds(&bytes).ok_or(VgpuError::Unsupported)?;
        (seeds, Some(scene.draws[..scene.draw_count as usize].to_vec()))
    } else {
        let count = submit.seed_count as usize;
        if count == 0
            || count > v::vgpu::MAX_RETAINED_TRANSFORM_SEEDS
            || submit.seeds[count..]
                .iter()
                .any(|seed| *seed != v::vgpu::RetainedTransformSeed::default())
        {
            return Err(VgpuError::Unsupported);
        }
        (submit.seeds[..count].to_vec(), None)
    };
    if let Some(textured) = textured {
        for (group, seed) in seeds.iter_mut().enumerate() {
            if seed.draw_group != 0 || seed.flags != 0 {
                return Err(VgpuError::Unsupported);
            }
            seed.draw_group = group as u32;
        }
        draw_ranges = Some(textured.ranges[..seeds.len()].to_vec());
    }
    let static_draw_count = submit.static_draw_count as usize;
    if static_draw_count > v::vgpu::MAX_RETAINED_STATIC_DRAWS
        || submit.static_draws[static_draw_count..]
            .iter()
            .any(|draw| *draw != v::vgpu::IndexedBatchDrawV2::default())
    {
        return Err(VgpuError::Unsupported);
    }
    let mesh_handle = RetainedMeshHandle::from_raw(submit.mesh);
    let cube_lease = cubes
        .map(|draw| {
            acquire_retained_cube_draw(principal, device_handle, mesh_handle, &submit.camera, draw)
        })
        .transpose()?;
    let surface_handle = SurfaceHandle::from_raw(submit.surface);
    let static_vertex_buffer = BufferHandle::from_raw(submit.static_vertex_buffer);
    let static_index_buffer = BufferHandle::from_raw(submit.static_index_buffer);
    let static_draw_keys = submit.static_draws[..static_draw_count]
        .iter()
        .map(|draw| RetainedStaticDrawKey {
            first_index: draw.first_index,
            base_vertex: draw.base_vertex,
        })
        .collect::<Vec<_>>();
    if submit.static_draws[..static_draw_count].iter().any(|draw| {
        draw.reserved != 0
            || draw.topology != v::vgpu::PRIMITIVE_TOPOLOGY_LINE_LIST
            || !retained_static_line_index_count_valid(draw.index_count)
            || draw.base_vertex < 0
    }) {
        return Err(VgpuError::Unsupported);
    }
    let (
        window_id,
        phys,
        producer_gpu,
        bytes,
        width,
        height,
        pitch,
        resident,
        retained_material,
        carrier,
        cached_line_meshes,
        pending_static_parts,
        pending_static_vertices,
    ) = {
        let mut broker = BROKER.lock();
        let device = lookup_device_mut(&mut broker, device_handle, principal)?;
        ensure_live(device)?;
        if device.picasso_setup_in_flight {
            return Err(VgpuError::Busy);
        }
        if !device.capabilities.contains(Capabilities::RENDER)
            || !device.capabilities.contains(Capabilities::COMPUTE)
            || !device.capabilities.contains(Capabilities::PRESENT)
        {
            return Err(VgpuError::PermissionDenied);
        }
        {
            let queue = lookup_queue_mut(device, queue_handle)?;
            if queue.class != QueueClass::Render || queue.in_flight != 0 {
                return Err(VgpuError::Busy);
            }
            queue.in_flight = 1;
        }
        let surface_epoch = device.epoch;
        let surface_meta = {
            let surface = match lookup_surface_mut(device, surface_handle) {
                Ok(surface) => surface,
                Err(error) => {
                    lookup_queue_mut(device, queue_handle)?.in_flight = 0;
                    return Err(error);
                }
            };
            if surface.epoch != surface_epoch || surface.in_flight != 1 {
                lookup_queue_mut(device, queue_handle)?.in_flight = 0;
                return Err(VgpuError::Busy);
            }
            surface.in_flight = 2;
            (
                surface.window_id,
                surface.phys,
                surface.producer_gpu,
                surface.bytes,
                surface.width,
                surface.height,
                surface.pitch,
            )
        };
        let (resident, carrier, double_sided) = {
            let record = match lookup_retained_mesh_mut(device, mesh_handle) {
                Ok(record) => record,
                Err(error) => {
                    lookup_surface_mut(device, surface_handle)?.in_flight = 1;
                    lookup_queue_mut(device, queue_handle)?.in_flight = 0;
                    return Err(error);
                }
            };
            if record.epoch != surface_epoch || record.in_flight != 0 {
                lookup_surface_mut(device, surface_handle)?.in_flight = 1;
                lookup_queue_mut(device, queue_handle)?.in_flight = 0;
                return Err(VgpuError::Busy);
            }
            record.in_flight = 1;
            (Arc::clone(&record.resident), record.carrier, record.double_sided)
        };
        if resident.bfly_history().is_some() && (submit.clear_rgba8_srgb != 0 || static_draw_count != 0) {
            return Err(reject_retained_submission(
                device,
                mesh_handle,
                surface_handle,
                queue_handle,
                VgpuError::Unsupported,
            ));
        }
        if submit.material.reserved != 0
            || submit
                .material
                .emissive_factor
                .iter()
                .any(|value| !value.is_finite())
        {
            return Err(reject_retained_submission(
                device,
                mesh_handle,
                surface_handle,
                queue_handle,
                VgpuError::Unsupported,
            ));
        }
        let mut material_textures = core::array::from_fn(|_| None);
        for (role, texture_id) in submit.material.textures.iter().copied().enumerate() {
            if texture_id == 0 {
                continue;
            }
            let texture_handle = RetainedTextureHandle::from_raw(texture_id);
            let texture = match lookup_retained_texture(device, texture_handle) {
                Ok(texture) if texture.writing => {
                    return Err(reject_retained_submission(
                        device,
                        mesh_handle,
                        surface_handle,
                        queue_handle,
                        VgpuError::Busy,
                    ));
                }
                Ok(texture) if texture.epoch == surface_epoch && texture.carrier == carrier => {
                    Arc::clone(&texture.resident)
                }
                Ok(_) => {
                    return Err(reject_retained_submission(
                        device,
                        mesh_handle,
                        surface_handle,
                        queue_handle,
                        VgpuError::DeviceLost,
                    ));
                }
                Err(error) => {
                    return Err(reject_retained_submission(
                        device,
                        mesh_handle,
                        surface_handle,
                        queue_handle,
                        error,
                    ));
                }
            };
            material_textures[role] = Some(texture);
        }
        let texture_presence = material_textures
            .iter()
            .enumerate()
            .fold(0, |mask, (role, texture)| mask | ((texture.is_some() as u32) << role));
        // V3 carries a V2 material envelope even for the dedicated baked cube.
        // Only its untouched default is allowed; this shader has no material API.
        let material_parameters = if scene.is_some()
            && resident.topology()
                == crate::intel::render::ResidentScenePrimitiveTopology::CubePatchList1
            && material_parameters == Some(v::vgpu::RetainedMaterialParameters::default())
        {
            None
        } else {
            material_parameters
        };
        if !retained_material_contract_accepts(
            resident.sampled_material(),
            resident.pbr_material(),
            material_parameters.is_some(),
            texture_presence,
            submit.material.emissive_factor,
        ) {
            return Err(reject_retained_submission(
                device,
                mesh_handle,
                surface_handle,
                queue_handle,
                VgpuError::Unsupported,
            ));
        }
        let parameters = if let Some(parameters) = material_parameters {
            match pack_retained_material_parameters(&parameters, texture_presence, double_sided) {
                Some(packed) => packed,
                None => {
                    return Err(reject_retained_submission(
                        device,
                        mesh_handle,
                        surface_handle,
                        queue_handle,
                        VgpuError::Unsupported,
                    ));
                }
            }
        } else {
            [0; 16]
        };
        let retained_material = RetainedMaterialSubmission {
            textures: material_textures,
            parameters,
        };
        let cached = match lookup_retained_mesh(device, mesh_handle)?
            .static_geometry
            .as_ref()
        {
            Some(geometry)
                if geometry.vertex_buffer == static_vertex_buffer
                    && geometry.index_buffer == static_index_buffer
                    && geometry.vertex_offset == submit.static_vertex_offset
                    && geometry.index_offset == submit.static_index_offset
                    && geometry.draws == static_draw_keys =>
            {
                Some((
                    Arc::clone(&geometry.meshes),
                    geometry.vertex_revision != submit.static_vertex_revision,
                ))
            }
            Some(_) => {
                lookup_retained_mesh_mut(device, mesh_handle)?.in_flight = 0;
                lookup_surface_mut(device, surface_handle)?.in_flight = 1;
                lookup_queue_mut(device, queue_handle)?.in_flight = 0;
                return Err(VgpuError::Unsupported);
            }
            None => None,
        };
        let (cached_line_meshes, pending_static_parts, pending_static_vertices) =
            if let Some((meshes, refresh_vertices)) = cached {
                let pending_vertices = if refresh_vertices {
                    let vertex_counts = meshes
                        .iter()
                        .map(|mesh| mesh.vertex_count)
                        .collect::<Vec<_>>();
                    match copy_retained_static_vertices(
                        device,
                        static_vertex_buffer,
                        submit.static_vertex_offset,
                        &submit.static_draws[..static_draw_count],
                        &vertex_counts,
                    ) {
                        Ok(vertices) => Some(vertices),
                        Err(error) => {
                            lookup_retained_mesh_mut(device, mesh_handle)?.in_flight = 0;
                            lookup_surface_mut(device, surface_handle)?.in_flight = 1;
                            lookup_queue_mut(device, queue_handle)?.in_flight = 0;
                            return Err(error);
                        }
                    }
                } else {
                    None
                };
                (Some(meshes), None, pending_vertices)
            } else {
                let static_parts = match copy_retained_static_parts(
                    device,
                    static_vertex_buffer,
                    static_index_buffer,
                    submit.static_vertex_offset,
                    submit.static_index_offset,
                    &submit.static_draws[..static_draw_count],
                ) {
                    Ok(parts) => parts,
                    Err(error) => {
                        lookup_retained_mesh_mut(device, mesh_handle)?.in_flight = 0;
                        lookup_surface_mut(device, surface_handle)?.in_flight = 1;
                        lookup_queue_mut(device, queue_handle)?.in_flight = 0;
                        return Err(error);
                    }
                };
                (None, Some(static_parts), None)
            };
        let staged = (
            surface_meta.0,
            surface_meta.1,
            surface_meta.2,
            surface_meta.3,
            surface_meta.4,
            surface_meta.5,
            surface_meta.6,
            resident,
            retained_material,
            carrier,
            cached_line_meshes,
            pending_static_parts,
            pending_static_vertices,
        );
        // This is the full carrier-preparation lease: static mesh mapping,
        // target/depth preinstall, encoding and exact retirement all run
        // outside BROKER, while close and another frame remain fenced.
        device.picasso_setup_in_flight = true;
        staged
    };

    // A new static geometry identity changes carrier-owned PPGTT mappings.
    // Camera-only vertex changes keep those mappings and immutable indices,
    // replacing just the resident vertex payload under the same setup lease.
    let line_meshes = if let Some(meshes) = cached_line_meshes {
        if let Some(vertex_parts) = pending_static_vertices {
            if vertex_parts.len() != meshes.len()
                || vertex_parts
                    .iter()
                    .zip(meshes.iter())
                    .any(|(vertices, mesh)| vertices.len() != mesh.vertex_count as usize)
            {
                rollback_retained_submission_lease(
                    principal,
                    device_handle,
                    queue_handle,
                    surface_handle,
                    mesh_handle,
                );
                return Err(VgpuError::DeviceLost);
            }
            for (mesh, vertices) in meshes.iter().zip(&vertex_parts) {
                if crate::intel::render::update_resident_triangle_vertices(mesh, vertices).is_err()
                {
                    // Leave the old revision recorded. A retry recopies and
                    // rewrites every part, including any already updated.
                    rollback_retained_submission_lease(
                        principal,
                        device_handle,
                        queue_handle,
                        surface_handle,
                        mesh_handle,
                    );
                    return Err(VgpuError::Unsupported);
                }
            }
            let committed = (|| -> Result<bool, VgpuError> {
                let mut broker = BROKER.lock();
                let device = lookup_device_mut(&mut broker, device_handle, principal)?;
                ensure_live(device)?;
                let device_epoch = device.epoch;
                let record = lookup_retained_mesh_mut(device, mesh_handle)?;
                if record.epoch != device_epoch
                    || record.in_flight != 1
                    || record.carrier != carrier
                {
                    return Ok(false);
                }
                let Some(geometry) = record.static_geometry.as_mut() else {
                    return Ok(false);
                };
                if geometry.vertex_buffer != static_vertex_buffer
                    || geometry.index_buffer != static_index_buffer
                    || geometry.vertex_offset != submit.static_vertex_offset
                    || geometry.index_offset != submit.static_index_offset
                    || geometry.draws != static_draw_keys
                    || !Arc::ptr_eq(&geometry.meshes, &meshes)
                {
                    return Ok(false);
                }
                geometry.vertex_revision = submit.static_vertex_revision;
                Ok(true)
            })();
            if !matches!(committed, Ok(true)) {
                let error = committed.err().unwrap_or(VgpuError::DeviceLost);
                rollback_retained_submission_lease(
                    principal,
                    device_handle,
                    queue_handle,
                    surface_handle,
                    mesh_handle,
                );
                return Err(error);
            }
        }
        meshes
    } else {
        let static_parts = pending_static_parts.expect("uncached static geometry has copied parts");
        let mut meshes = Vec::with_capacity(static_parts.len());
        for (vertices, indices) in &static_parts {
            match crate::intel::render::create_picasso_resident_indexed_mesh(
                carrier,
                vertices,
                indices,
                crate::intel::render::ResidentScenePrimitiveTopology::LineList,
            ) {
                Ok(mesh) => meshes.push(mesh),
                Err(_) => {
                    for mesh in &meshes {
                        let _ = crate::intel::render::release_resident_triangle_mesh(mesh);
                    }
                    rollback_retained_submission_lease(
                        principal,
                        device_handle,
                        queue_handle,
                        surface_handle,
                        mesh_handle,
                    );
                    return Err(VgpuError::OutOfMemory);
                }
            }
        }
        let meshes = Arc::new(meshes);
        let published = {
            let mut broker = BROKER.lock();
            let device = lookup_device_mut(&mut broker, device_handle, principal)?;
            ensure_live(device)?;
            let device_epoch = device.epoch;
            let record = lookup_retained_mesh_mut(device, mesh_handle)?;
            if record.epoch != device_epoch
                || record.in_flight != 1
                || record.carrier != carrier
                || record.static_geometry.is_some()
            {
                false
            } else {
                record.static_geometry = Some(RetainedStaticGeometry {
                    vertex_buffer: static_vertex_buffer,
                    index_buffer: static_index_buffer,
                    vertex_offset: submit.static_vertex_offset,
                    index_offset: submit.static_index_offset,
                    vertex_revision: submit.static_vertex_revision,
                    draws: static_draw_keys,
                    meshes: Arc::clone(&meshes),
                });
                true
            }
        };
        if !published {
            for mesh in meshes.iter() {
                let _ = crate::intel::render::release_resident_triangle_mesh(mesh);
            }
            rollback_retained_submission_lease(
                principal,
                device_handle,
                queue_handle,
                surface_handle,
                mesh_handle,
            );
            return Err(VgpuError::DeviceLost);
        }
        meshes
    };

    if let Err(reason) = crate::intel::render::update_resident_picasso_retained_transform_seeds(
        &resident,
        &submit.camera,
        &seeds,
        draw_ranges.as_deref(),
    ) {
        crate::log_warn!(
            target: "render";
            "picasso-retained: transform-submit rejected reason={} seeds={} scene_capacity={}\n",
            reason, seeds.len(), v::vgpu::MAX_RETAINED_SCENE_INSTANCES,
        );
        rollback_retained_submission_lease(
            principal,
            device_handle,
            queue_handle,
            surface_handle,
            mesh_handle,
        );
        return Err(VgpuError::Unsupported);
    }
    let destination = match crate::intel::gpgpu::GpgpuRgba8Surface::new(
        phys,
        producer_gpu,
        bytes,
        width,
        height,
        pitch,
    ) {
        Some(destination) => destination,
        None => {
            rollback_retained_submission_lease(
                principal,
                device_handle,
                queue_handle,
                surface_handle,
                mesh_handle,
            );
            return Err(VgpuError::Unsupported);
        }
    };
    let line_draws = line_meshes
        .iter()
        .zip(&submit.static_draws[..static_draw_count])
        .map(|(mesh, draw)| crate::intel::render::ResidentSceneDraw {
            depth_flags: None,
            mesh,
            rgba: draw.rgba8_srgb.to_le_bytes(),
            sampled_texture: None,
            fragment_contract: crate::intel::render::ResidentSceneFragmentContract::ConstantRgba,
            viewport_translation_px: [0.0, 0.0],
            topology: crate::intel::render::ResidentScenePrimitiveTopology::LineList,
            point_width_px: 0,
            line_width_px: 0.0,
            clip_adjacency: false,
        })
        .collect::<Vec<_>>();
    let render_material = retained_material.base_color().map(|base_color| {
        crate::intel::render::ResidentRetainedMaterial {
            group_base_colors: (!group_textures.is_empty()).then(|| {
                core::array::from_fn(|i| {
                    group_textures.get(i).unwrap_or(&group_textures[0]).as_ref()
                })
            }),
            base_color,
            metallic_roughness: retained_material.textures
                [v::vgpu::RETAINED_MATERIAL_METALLIC_ROUGHNESS]
                .as_deref(),
            emissive: retained_material.textures[v::vgpu::RETAINED_MATERIAL_EMISSIVE].as_deref(),
            occlusion: retained_material.textures[v::vgpu::RETAINED_MATERIAL_OCCLUSION].as_deref(),
            normal: retained_material.textures[v::vgpu::RETAINED_MATERIAL_NORMAL].as_deref(),
            parameters: retained_material.parameters,
        }
    });
    let previous = resident.bfly_frame_history(&submit.camera).and_then(|history| {
        crate::ui4::blueprint_ui4::pin_vgpu_previous_frame(
            owner,
            window_id,
            surface_handle.raw(),
            destination,
        )
        .map(|previous| (history, previous))
    });
    let rendered =
        crate::intel::render::render_resident_retained_with_static_draws_direct_to_surface(
            &resident,
            cube_lease.as_ref().map(|lease| lease.resident.as_ref()),
            render_material,
            &line_draws,
            Some(submit.clear_rgba8_srgb.to_le_bytes()),
            destination,
            false,
        );
    if let Err(reason) = rendered.as_ref() {
        crate::log_error!(target: "render";
            "picasso-carrier reject carrier={} device=0x{:X} epoch={} stage=retained-frame-render reason={}\n",
            carrier.carrier().label(), carrier.device_raw(), carrier.epoch(), reason,
        );
    }
    if matches!(rendered, Err("render-busy")) {
        rollback_retained_submission_lease(
            principal,
            device_handle,
            queue_handle,
            surface_handle,
            mesh_handle,
        );
        return Err(VgpuError::Busy);
    }
    let expected_draws = resident.draw_group_count()
        + static_draw_count
        + cube_lease
            .as_ref()
            .map_or(0, |lease| lease.resident.draw_group_count());
    let release = rendered
        .ok()
        .and_then(|result| {
            (result.completed_draws == expected_draws
                && result.requested_draws == expected_draws
                && !result.present_copy_performed)
                .then_some(result.release_fence)
                .flatten()
        })
        .filter(|release| release.matches(phys, bytes))
        .map(crate::ui4::FrameGpuRelease::ResidentScene);
    let release = match (release, previous) {
        (Some(raster_release), Some((style, previous))) => {
            let history = crate::intel::gpgpu::bfly_history_rgba8_surface_full(
                previous.surface,
                destination,
                style,
            );
            if let Some(release) = history.release.filter(|release| history.ok && release.matches(phys, bytes)) {
                Some(crate::ui4::FrameGpuRelease::Compute(release))
            } else if history.submitted {
                // An unretired read can outlive the window. Keep its real
                // front-buffer lease pinned while the writer is quarantined.
                if !history.ok {
                    core::mem::forget(previous);
                }
                None
            } else {
                crate::log_rate_limited!(
                    target: "render";
                    level: crate::log_os::LogLevel::Warn;
                    first: 3;
                    every: 120;
                    "bfly trail pass rejected before submit; publishing raster output\n",
                );
                Some(raster_release)
            }
        }
        (release, _) => release,
    };
    let Some(release) = release else {
        let mut broker = BROKER.lock();
        if let Ok(device) = lookup_device_mut(&mut broker, device_handle, principal) {
            device.picasso_setup_in_flight = false;
            device.picasso_carrier_quarantined = true;
            device.lost = true;
            if let Ok(mesh) = lookup_retained_mesh_mut(device, mesh_handle) {
                mesh.in_flight = 0;
            }
            if let Ok(queue) = lookup_queue_mut(device, queue_handle) {
                queue.in_flight = 0;
                queue.timeline.failures = queue.timeline.failures.saturating_add(1);
            }
            if let Ok(surface) = lookup_surface_mut(device, surface_handle) {
                surface.in_flight = 3;
            }
        }
        return Err(VgpuError::DeviceLost);
    };
    retire_retained_submission_lease(
        principal,
        device_handle,
        queue_handle,
        surface_handle,
        mesh_handle,
        release,
    )
}

/// Keep mutable sampled pixels at one resident address. A staged render Arc
/// makes CPU updates Busy; device loss keeps the allocation pinned until reset.
// The active indexed operation pins the device while Render0 mappings are
// created outside BROKER, matching the atlas allocation lock order.
fn prepare_figure_depth(
    principal: Principal,
    device_handle: DeviceHandle,
    window_id: u32,
    width: u32,
    height: u32,
) -> Result<Arc<crate::intel::render::DrawableDepth>, VgpuError> {
    let bytes =
        crate::intel::render::drawable_depth_bytes(width, height).ok_or(VgpuError::Unsupported)?;
    let old = {
        let mut broker = BROKER.lock();
        let device = lookup_device_mut(&mut broker, device_handle, principal)?;
        ensure_live(device)?;
        if !device.voxy_stream_in_flight {
            return Err(VgpuError::Busy);
        }
        let existing = device
            .drawable_depths
            .iter()
            .position(|(id, _)| *id == window_id);
        if let Some(index) = existing {
            let depth = &device.drawable_depths[index].1;
            if depth.matches(width, height) {
                return Ok(Arc::clone(depth));
            }
            if Arc::strong_count(depth) != 1 {
                return Err(VgpuError::Busy);
            }
        }
        let old_bytes = existing.map_or(0, |index| device.drawable_depths[index].1.bytes());
        let used = device.memory_used.saturating_sub(old_bytes);
        if (existing.is_none() && device.drawable_depths.len() >= 16)
            || used.saturating_add(bytes) > device.quota.memory_bytes
        {
            return Err(VgpuError::QuotaExceeded);
        }
        let old = existing.map(|index| device.drawable_depths.swap_remove(index).1);
        device.memory_used = used + bytes;
        old
    };
    if let Some(old) = old {
        if !crate::intel::render::release_drawable_depth(&old) {
            let mut broker = BROKER.lock();
            let device = lookup_device_mut(&mut broker, device_handle, principal)?;
            device.memory_used = device.memory_used.saturating_sub(bytes) + old.bytes();
            device.drawable_depths.push((window_id, old));
            device.lost = true;
            return Err(VgpuError::DeviceLost);
        }
    }
    let created = crate::intel::render::create_drawable_depth(width, height);
    let mut broker = BROKER.lock();
    let device = lookup_device_mut(&mut broker, device_handle, principal)?;
    match created {
        Ok(depth) => {
            let depth = Arc::new(depth);
            device.drawable_depths.push((window_id, Arc::clone(&depth)));
            Ok(depth)
        }
        Err(reason) => {
            device.memory_used = device.memory_used.saturating_sub(bytes);
            crate::log_warn!(target: "vgpu";
                "vgpu-indexed: resource-failed resource=figure-depth reason={} target={}x{}\n", reason, width, height);
            Err(VgpuError::OutOfMemory)
        }
    }
}

fn indexed_stream_atlas_source(
    record: &BufferRecord,
    draw: &Ui4IndexedDrawDescriptor,
) -> Result<crate::intel::gpgpu::GpgpuRgba8Surface, VgpuError> {
    // Exact usage excludes storage, copy targets, and directly guest-mapped
    // pages. The broker owns all writes to this host DMA staging buffer.
    if record.usage != BUFFER_USAGE_MAP_WRITE
        || draw.texture_width > 4096
        || draw.texture_height > 4096
        || draw.texture_pitch > 1 << 18 // Gen12 SURFACE_PITCH stores pitch minus one.
        || draw.texture_pitch % 4 != 0
        || (draw.texture_pitch as usize)
            .checked_mul(draw.texture_height as usize)
            .is_none_or(|bytes| bytes > record.bytes)
    {
        return Err(VgpuError::Unsupported);
    }
    if record.in_flight != 0 {
        return Err(VgpuError::Busy);
    }
    let BufferBacking::Dma { phys, .. } = record.backing else {
        return Err(VgpuError::Unsupported);
    };
    crate::intel::gpgpu::GpgpuRgba8Surface::new(
        phys,
        record.gpu,
        record.bytes,
        draw.texture_width,
        draw.texture_height,
        draw.texture_pitch,
    )
    .ok_or(VgpuError::Unsupported)
}

fn prepare_indexed_stream_atlas(
    principal: Principal,
    device_handle: DeviceHandle,
    draw: &Ui4IndexedDrawDescriptor,
    source: crate::intel::gpgpu::GpgpuRgba8Surface,
) -> Result<Arc<crate::intel::render::ResidentSampledTexture>, VgpuError> {
    {
        let mut broker = BROKER.lock();
        let device = lookup_device_mut(&mut broker, device_handle, principal)?;
        ensure_live(device)?;
        let record = lookup_buffer_mut(device, draw.sampled_texture)?;
        if let Some(atlas) = record.indexed_atlas.as_mut() {
            // A shape change only changes the sampled view. The backing is
            // mapped to its full capacity and locked against writes until
            // the draw, including resolve, has retired.
            let view = Arc::get_mut(atlas).ok_or(VgpuError::Busy)?;
            view.width = source.width;
            view.height = source.height;
            view.pitch = source.pitch_bytes;
            view.sampler_flags = draw.sampler_flags;
            return Ok(Arc::clone(atlas));
        }
    }
    // Map the original staging pages in Render0 outside BROKER. Buffer
    // creation and writes already flush the bytes before publishing them.
    let mut atlas = crate::intel::render::import_resident_sampled_rgba8_texture(source, false)
        .map_err(|_| VgpuError::OutOfMemory)?;
    atlas.sampler_flags = draw.sampler_flags;
    let atlas = Arc::new(atlas);
    let mut broker = BROKER.lock();
    let device = lookup_device_mut(&mut broker, device_handle, principal)?;
    lookup_buffer_mut(device, draw.sampled_texture)?.indexed_atlas = Some(Arc::clone(&atlas));
    ensure_live(device)?;
    Ok(atlas)
}

fn prepare_indexed_stream_mesh(
    principal: Principal,
    device_handle: DeviceHandle,
    vertices: &[[f32; 5]],
    indices: &[u32],
    topology: crate::intel::render::ResidentScenePrimitiveTopology,
) -> Result<(
    Arc<crate::intel::render::ResidentTriangleMesh>,
    Option<crate::intel::render::IndexedStreamMeshUpdateTiming>,
), VgpuError> {
    use crate::intel::render;

    let (mut previous, allocation) = {
        let mut broker = BROKER.lock();
        let device = lookup_device_mut(&mut broker, device_handle, principal)?;
        ensure_live(device)?;
        let previous = device.indexed_stream.mesh.as_ref();
        if previous.is_some_and(|mesh| Arc::strong_count(mesh) != 1) {
            return Err(VgpuError::Busy);
        }
        let allocation = if previous.is_some_and(|mesh| {
            render::resident_streaming_textured_indexed_mesh_fits(mesh, vertices.len(), indices.len())
        }) {
            None
        } else {
            let previous_bytes = previous.map_or(0, |mesh| mesh.storage_bytes);
            let vertex_capacity = vertices
                .len()
                .checked_next_power_of_two()
                .ok_or(VgpuError::OutOfMemory)?;
            let index_capacity = indices
                .len()
                .checked_next_power_of_two()
                .ok_or(VgpuError::OutOfMemory)?;
            let capacities = if let Some(skin) = device.indexed_stream.live_skin.as_ref() {
                // Compute aliases these exact pages. Register before the
                // first draw so the resident geometry can retain them.
                if previous.is_some()
                    || vertices.len() > skin.capacities.0
                    || indices.len() > skin.capacities.1
                {
                    return Err(VgpuError::Unsupported);
                }
                [skin.capacities; 2]
            } else {
                // Fit the exact lengths if quota cannot accommodate growth.
                [(vertex_capacity, index_capacity), (vertices.len(), indices.len())]
            };
            let (vertex_capacity, index_capacity, charge, reserved) =
                capacities
                .into_iter()
                .find_map(|(vertices, indices)| {
                    let charge = render::resident_streaming_textured_indexed_mesh_storage_bytes(
                        vertices, indices,
                    )?;
                    let reserved = charge.saturating_sub(previous_bytes);
                    (device.memory_used.saturating_add(reserved) <= device.quota.memory_bytes)
                        .then_some((vertices, indices, charge, reserved))
                })
                .ok_or(VgpuError::QuotaExceeded)?;
            device.memory_used += reserved;
            Some((vertex_capacity, index_capacity, charge, reserved))
        };
        (device.indexed_stream.mesh.take(), allocation)
    };

    let mut released_bytes = 0;
    let result = if let Some((vertex_capacity, index_capacity, _, reserved)) = allocation {
        // The previous draw retired before we took this lease. Unmap the
        // old mesh outside BROKER and keep it on an uncertain release.
        if let Some(mesh) = previous.as_ref() {
            if !render::release_resident_triangle_mesh(mesh) {
                let mut broker = BROKER.lock();
                let device = lookup_device_mut(&mut broker, device_handle, principal)?;
                device.memory_used -= reserved;
                device.indexed_stream.mesh = previous;
                device.indexed_stream.quarantined = true;
                device.lost = true;
                return Err(VgpuError::DeviceLost);
            }
            released_bytes = mesh.storage_bytes;
            previous = None;
        }
        render::create_resident_streaming_textured_indexed_mesh(
            vertices, indices, topology, vertex_capacity, index_capacity,
        )
        .map(|mesh| (Arc::new(mesh), None))
        .map_err(|_| VgpuError::OutOfMemory)
    } else {
        let mesh = previous
            .as_mut()
            .and_then(Arc::get_mut)
            .expect("leased resident mesh");
        render::update_resident_streaming_textured_indexed_mesh(
            mesh, vertices, indices, topology, indexed_stream_flushopt_enabled(),
        )
        .map(|timing| (previous.take().expect("updated resident mesh"), Some(timing)))
        .map_err(|_| VgpuError::Unsupported)
    };

    let mut broker = BROKER.lock();
    let device = lookup_device_mut(&mut broker, device_handle, principal)?;
    match result {
        Ok((mesh, timing)) => {
            if let Some((_, _, charge, reserved)) = allocation {
                device.memory_used -= released_bytes + reserved - charge;
            }
            device.indexed_stream.mesh = Some(Arc::clone(&mesh));
            ensure_live(device)?;
            Ok((mesh, timing))
        }
        Err(error) => {
            if let Some((_, _, _, reserved)) = allocation {
                device.memory_used -= released_bytes + reserved;
            }
            device.indexed_stream.mesh = previous;
            Err(error)
        }
    }
}

fn prepare_voxy_atlas(
    principal: Principal,
    device_handle: DeviceHandle,
    draw: &Ui4IndexedDrawDescriptor,
) -> Result<Arc<crate::intel::render::ResidentSampledTexture>, VgpuError> {
    let shape = [
        draw.texture_width,
        draw.texture_height,
        draw.texture_pitch,
        draw.sampler_flags,
    ];
    let (pixels, byte_len) = {
        let mut broker = BROKER.lock();
        let device = lookup_device_mut(&mut broker, device_handle, principal)?;
        ensure_live(device)?;
        if !device.voxy_stream_in_flight {
            return Err(VgpuError::Busy);
        }
        let record = lookup_buffer(device, draw.sampled_texture)?;
        if let Some(cache) = record.sampled.as_ref() {
            if cache.shape != shape || !cache.streaming {
                return Err(VgpuError::Unsupported);
            }
            return Ok(Arc::clone(&cache.resident));
        }
        let byte_len = (draw.texture_pitch as usize)
            .checked_mul(draw.texture_height as usize)
            .ok_or(VgpuError::Unsupported)?;
        if draw.texture_width == 0
            || draw.texture_height == 0
            || draw.texture_width > 4096
            || draw.texture_height > 4096
            || draw.texture_pitch < draw.texture_width.saturating_mul(4)
            || draw.texture_pitch % 4 != 0
            || draw.sampler_flags != 0
            || record.usage != BUFFER_USAGE_MAP_WRITE
            || byte_len > record.bytes
        {
            return Err(VgpuError::Unsupported);
        }
        if record.in_flight != 0 {
            return Err(VgpuError::Busy);
        }
        if device.memory_used.saturating_add(byte_len) > device.quota.memory_bytes {
            return Err(VgpuError::QuotaExceeded);
        }
        let virt = match record.backing {
            BufferBacking::Dma { virt, .. } => virt,
            BufferBacking::GuestPages { .. } => return Err(VgpuError::Unsupported),
        };
        let mut pixels = Vec::new();
        pixels
            .try_reserve_exact(byte_len)
            .map_err(|_| VgpuError::OutOfMemory)?;
        crate::intel::dma_flush(virt, byte_len);
        pixels.extend_from_slice(unsafe { core::slice::from_raw_parts(virt, byte_len) });
        lookup_buffer_mut(device, draw.sampled_texture)?.in_flight = 1;
        device.memory_used += byte_len;
        (pixels, byte_len)
    };
    let created = crate::intel::render::create_resident_sampled_rgba8_texture(
        shape[0], shape[1], shape[2], shape[3], &pixels,
    );
    let mut broker = BROKER.lock();
    let device = lookup_device_mut(&mut broker, device_handle, principal)?;
    lookup_buffer_mut(device, draw.sampled_texture)?.in_flight = 0;
    let texture = match created {
        Ok(texture) => Arc::new(texture),
        Err(reason) => {
            device.memory_used = device.memory_used.saturating_sub(byte_len);
            crate::log_error!(target: "render";
                "voxy-wgpu: phase=atlas-allocation-rejected reason={} shape={}x{} bytes={}\n",
                reason, shape[0], shape[1], byte_len);
            return Err(VgpuError::OutOfMemory);
        }
    };
    lookup_buffer_mut(device, draw.sampled_texture)?.sampled = Some(SampledBufferCache {
        shape,
        bytes: byte_len,
        streaming: true,
        resident: Arc::clone(&texture),
    });
    crate::log_important!(target: "render";
        "voxy-wgpu: phase=atlas-resident shape={}x{} bytes={} gpu=0x{:X} format=rgba8-unorm sampler=nearest-clamp updates=retired-in-place\n",
        shape[0], shape[1], byte_len, texture.storage.gpu_base());
    ensure_live(device)?;
    Ok(texture)
}

// Source handles include generations. Switching draws never overwrites the
// GPU payload of another source; the active fields only select a retained entry.
fn select_voxy_retained_stream(device: &mut VirtualDevice, key: VoxyStreamKey) {
    if device.voxy_stream_key == Some(key) {
        return;
    }
    if let (Some(previous), Some(mesh)) =
        (device.voxy_stream_key.take(), device.voxy_stream_mesh.take())
    {
        device.voxy_retained_streams.push(VoxyRetainedStream {
            key: previous,
            source: device.voxy_stream_source.take(),
            mesh,
        });
    } else {
        device.voxy_stream_source = None;
    }
    if let Some(index) = device
        .voxy_retained_streams
        .iter()
        .position(|entry| entry.key == key)
    {
        let entry = device.voxy_retained_streams.swap_remove(index);
        device.voxy_stream_mesh = Some(entry.mesh);
        device.voxy_stream_source = entry.source;
    }
    device.voxy_stream_key = Some(key);
}

fn release_voxy_retained_buffer(
    device: &mut VirtualDevice,
    buffer: BufferHandle,
) -> Result<(), VgpuError> {
    let matches = |key: VoxyStreamKey| key.vertex_buffer == buffer || key.index_buffer == buffer;
    if device.voxy_stream_key.is_some_and(matches) {
        if device
            .voxy_stream_mesh
            .as_ref()
            .is_some_and(|mesh| Arc::strong_count(mesh) != 1)
        {
            return Err(VgpuError::Busy);
        }
        if let Some(mesh) = device.voxy_stream_mesh.as_ref() {
            if !crate::intel::render::release_resident_triangle_mesh(mesh) {
                device.voxy_stream_quarantined = true;
                device.lost = true;
                return Err(VgpuError::DeviceLost);
            }
            device.memory_used = device.memory_used.saturating_sub(mesh.storage_bytes);
        }
        device.voxy_stream_mesh = None;
        device.voxy_stream_source = None;
        device.voxy_stream_key = None;
    }
    let mut index = 0;
    while index < device.voxy_retained_streams.len() {
        let entry = &device.voxy_retained_streams[index];
        if !matches(entry.key) {
            index += 1;
            continue;
        }
        if Arc::strong_count(&entry.mesh) != 1 {
            return Err(VgpuError::Busy);
        }
        if !crate::intel::render::release_resident_triangle_mesh(&entry.mesh) {
            device.voxy_stream_quarantined = true;
            device.lost = true;
            return Err(VgpuError::DeviceLost);
        }
        device.memory_used = device.memory_used.saturating_sub(entry.mesh.storage_bytes);
        device.voxy_retained_streams.swap_remove(index);
    }
    Ok(())
}

/// Snapshot only changed byte ranges while the broker owns the source buffers.
/// Colored lines reserve the source buffers' full capacity on the first draw.
/// Native storage is updated after dropping BROKER; the operation lease keeps
/// both source handles and the resident allocation alive through retirement.
fn stage_voxy_stream_update(
    device: &mut VirtualDevice,
    draw: &Ui4IndexedDrawDescriptor,
) -> Result<VoxyStreamUpdate, VgpuError> {
    let index_start = draw
        .index_offset
        .checked_add(
            (draw.first_index as usize)
                .checked_mul(4)
                .ok_or(VgpuError::Unsupported)?,
        )
        .ok_or(VgpuError::Unsupported)?;
    select_voxy_retained_stream(
        device,
        VoxyStreamKey {
            vertex_buffer: draw.vertex_buffer,
            index_buffer: draw.index_buffer,
            vertex_offset: draw.vertex_offset,
            index_start,
            topology: draw.topology,
        },
    );
    let same_source = device.voxy_stream_source.as_ref().is_some_and(|source| {
        source.vertex_buffer == draw.vertex_buffer
            && source.index_buffer == draw.index_buffer
            && source.vertex_offset == draw.vertex_offset
            && source.index_start == index_start
    });
    let mut source = if same_source {
        device
            .voxy_stream_source
            .take()
            .expect("matching Voxy source")
    } else {
        device.voxy_stream_source = None;
        VoxyStreamSource {
            vertex_buffer: draw.vertex_buffer,
            index_buffer: draw.index_buffer,
            vertex_offset: draw.vertex_offset,
            index_start,
            vertex_revision: 0,
            index_revision: 0,
            validated_vertices: 0,
            indices: Vec::new(),
            identity_indices: true,
        }
    };
    let index_record = lookup_buffer(device, draw.index_buffer)?;
    if index_record.usage & BUFFER_USAGE_INDEX == 0 {
        return Err(VgpuError::PermissionDenied);
    }
    if index_record.in_flight != 0 {
        return Err(VgpuError::Busy);
    }
    // Both colored-vertex topologies use one stream sized from the whole
    // buffer budget. An exact-fit triangle stream reallocated whenever a later
    // frame needed more vertices, and every such reallocation faulted the GPU.
    let fixed_line_stream = matches!(
        draw.topology,
        crate::intel::render::ResidentScenePrimitiveTopology::LineList
            | crate::intel::render::ResidentScenePrimitiveTopology::TriangleList
    );
    let index_bytes = if fixed_line_stream {
        index_record.requested_bytes
    } else {
        index_record.bytes
    };
    let index_revision = index_record.write_revision;
    let index_count = draw.index_count as usize;
    let capacity = crate::intel::render::VOXY_HEADLESS_MAX_STREAM_CAPACITY;
    let index_end = index_start
        .checked_add(index_count.checked_mul(4).ok_or(VgpuError::Unsupported)?)
        .ok_or(VgpuError::Unsupported)?;
    if index_count == 0 || index_count > capacity || index_end > index_bytes {
        return Err(VgpuError::Unsupported);
    }
    let index_virt = match index_record.backing {
        BufferBacking::Dma { virt, .. } => virt,
        BufferBacking::GuestPages { .. } => return Err(VgpuError::Unsupported),
    };
    if !same_source || source.index_revision != index_revision {
        source.indices.clear();
        source.identity_indices = true;
    }
    let old_indices = source.indices.len();
    let mut index_updates = Vec::new();
    if old_indices < index_count {
        let raw = unsafe {
            core::slice::from_raw_parts(
                index_virt.add(index_start + old_indices * 4),
                (index_count - old_indices) * 4,
            )
        };
        for bytes in raw.chunks_exact(4) {
            let index = u32::from_le_bytes(bytes.try_into().expect("four-byte index"));
            source.identity_indices &= index as usize == source.indices.len();
            if index as usize >= capacity {
                return Err(VgpuError::Unsupported);
            }
            source.indices.push(index);
        }
        index_updates.push((old_indices * 4, raw.to_vec()));
    }
    let vertex_count = if source.identity_indices {
        index_count
    } else {
        source.indices[..index_count]
            .iter()
            .copied()
            .max()
            .ok_or(VgpuError::Unsupported)? as usize
            + 1
    };
    let vertex_record = lookup_buffer(device, draw.vertex_buffer)?;
    if vertex_record.usage & BUFFER_USAGE_VERTEX == 0 {
        return Err(VgpuError::PermissionDenied);
    }
    if vertex_record.in_flight != 0 {
        return Err(VgpuError::Busy);
    }
    let vertex_bytes = vertex_count.checked_mul(32).ok_or(VgpuError::Unsupported)?;
    let vertex_end = draw
        .vertex_offset
        .checked_add(vertex_bytes)
        .ok_or(VgpuError::Unsupported)?;
    let vertex_budget = if fixed_line_stream {
        vertex_record.requested_bytes
    } else {
        vertex_record.bytes
    };
    if draw.vertex_offset != 80 || vertex_end > vertex_budget {
        return Err(VgpuError::Unsupported);
    }
    let vertex_virt = match vertex_record.backing {
        BufferBacking::Dma { virt, .. } => virt,
        BufferBacking::GuestPages { .. } => return Err(VgpuError::Unsupported),
    };
    let camera_bytes = unsafe { core::slice::from_raw_parts(vertex_virt, 80) };
    let mut camera = [0.0f32; 20];
    for (value, bytes) in camera.iter_mut().zip(camera_bytes.chunks_exact(4)) {
        *value = f32::from_le_bytes(bytes.try_into().expect("four-byte camera component"));
    }
    if camera.iter().any(|value| !value.is_finite())
        || camera[16] <= 0.0
        || camera[17] <= 0.0
        || camera[18] <= 0.0
        || camera[19] <= camera[18]
    {
        return Err(VgpuError::Unsupported);
    }
    let resident_capacity = if fixed_line_stream {
        colored_line_resident_capacity(vertex_budget, draw.vertex_offset, index_bytes, index_start)
    } else {
        crate::intel::render::voxy_headless_stream_capacity(vertex_count, index_count)
    }
    .ok_or(VgpuError::Unsupported)?;
    let grow = !fixed_line_stream
        && device.voxy_stream_mesh.as_ref().is_some_and(|mesh| {
            vertex_count.max(index_count) > mesh.vertex_bytes as usize / 32
        });
    if grow {
        index_updates.clear();
        let raw =
            unsafe { core::slice::from_raw_parts(index_virt.add(index_start), index_count * 4) };
        index_updates.push((0, raw.to_vec()));
    }
    let mut dirty = Vec::new();
    if !same_source || grow {
        record_dirty_range(&mut dirty, 0..vertex_bytes);
    } else {
        if source.vertex_revision != vertex_record.write_revision {
            for range in &vertex_record.dirty_ranges {
                let start = range.start.max(draw.vertex_offset);
                let end = range.end.min(vertex_end);
                if start < end {
                    let relative_start = (start - draw.vertex_offset) / 32 * 32;
                    let relative_end = (end - draw.vertex_offset).div_ceil(32) * 32;
                    record_dirty_range(&mut dirty, relative_start..relative_end);
                }
            }
        }
        if vertex_count > source.validated_vertices {
            record_dirty_range(&mut dirty, source.validated_vertices * 32..vertex_bytes);
        }
    }
    let mut vertex_updates = Vec::with_capacity(dirty.len());
    for range in dirty {
        let raw = unsafe {
            core::slice::from_raw_parts(
                vertex_virt.add(draw.vertex_offset + range.start),
                range.len(),
            )
        };
        if raw.chunks_exact(4).any(|bytes| {
            !f32::from_le_bytes(bytes.try_into().expect("four-byte vertex component")).is_finite()
        }) {
            return Err(VgpuError::Unsupported);
        }
        vertex_updates.push((range.start, raw.to_vec()));
    }
    let mut first_vertex = [0.0; 8];
    let first_bytes =
        unsafe { core::slice::from_raw_parts(vertex_virt.add(draw.vertex_offset), 32) };
    for (value, bytes) in first_vertex.iter_mut().zip(first_bytes.chunks_exact(4)) {
        *value = f32::from_le_bytes(bytes.try_into().expect("first vertex component"));
    }
    source.vertex_revision = vertex_record.write_revision;
    source.index_revision = index_revision;
    // Shrinking forgets the hidden tail: growing again must validate it even
    // if an intervening write touched bytes outside the smaller live range.
    source.validated_vertices = vertex_count;
    lookup_buffer_mut(device, draw.vertex_buffer)?
        .dirty_ranges
        .clear();
    lookup_buffer_mut(device, draw.index_buffer)?
        .dirty_ranges
        .clear();
    device.voxy_stream_source = Some(source);
    Ok(VoxyStreamUpdate {
        vertices: vertex_updates,
        indices: index_updates,
        camera,
        vertex_count,
        resident_capacity,
        index_count: draw.index_count,
        first_vertex: Some(first_vertex),
    })
}

fn colored_line_resident_capacity(
    vertex_bytes: usize,
    vertex_offset: usize,
    index_bytes: usize,
    index_start: usize,
) -> Option<usize> {
    let vertices = vertex_bytes.checked_sub(vertex_offset)? / 32;
    let indices = index_bytes.checked_sub(index_start)? / 4;
    if vertices == 0 || indices < 2 {
        return None;
    }
    crate::intel::render::voxy_headless_stream_capacity(vertices, indices)
}

fn prepare_voxy_stream_mesh_raw(
    principal: Principal,
    device_handle: DeviceHandle,
    update: &VoxyStreamUpdate,
    topology: crate::intel::render::ResidentScenePrimitiveTopology,
) -> Result<Arc<crate::intel::render::ResidentTriangleMesh>, VgpuError> {
    let needed = update.vertex_count.max(update.index_count as usize);
    let capacity = update.resident_capacity;
    let charge = crate::intel::render::voxy_headless_stream_storage_bytes(capacity)
        .ok_or(VgpuError::OutOfMemory)?;
    let existing = {
        let mut broker = BROKER.lock();
        let device = lookup_device_mut(&mut broker, device_handle, principal)?;
        ensure_live(device)?;
        if !device.voxy_stream_in_flight {
            return Err(VgpuError::Busy);
        }
        let existing = device.voxy_stream_mesh.as_ref();
        if let Some(mesh) = existing.filter(|mesh| mesh.vertex_bytes as usize / 32 >= needed) {
            Some(Arc::clone(mesh))
        } else {
            if existing.is_some()
                && topology == crate::intel::render::ResidentScenePrimitiveTopology::LineList
            {
                return Err(VgpuError::Unsupported);
            }
            if device.memory_used.saturating_add(charge) > device.quota.memory_bytes {
                device.voxy_stream_source = None;
                return Err(VgpuError::OutOfMemory);
            }
            device.memory_used += charge;
            None
        }
    };
    if let Some(mesh) = existing {
        crate::intel::render::update_resident_voxy_headless_streaming_mesh_raw(
            &mesh,
            &update.vertices,
            &update.indices,
            &update.camera,
            update.index_count,
            topology,
        )
        .map_err(|_| VgpuError::Unsupported)?;
        return Ok(mesh);
    }
    let created = crate::intel::render::create_resident_voxy_headless_streaming_mesh_raw(
        capacity,
        &update.vertices,
        &update.indices,
        &update.camera,
        update.index_count,
        topology,
    );
    let mut broker = BROKER.lock();
    let device = lookup_device_mut(&mut broker, device_handle, principal)?;
    let mesh = match created {
        Ok(mesh) => Arc::new(mesh),
        Err(reason) => {
            device.memory_used = device.memory_used.saturating_sub(charge);
            device.voxy_stream_source = None;
            crate::log_warn!(target: "render"; "voxy-wgpu: stream allocation rejected reason={}\n", reason);
            return Err(VgpuError::OutOfMemory);
        }
    };
    if let Some(previous) = device.voxy_stream_mesh.replace(Arc::clone(&mesh)) {
        // The prior producer retired before this submission lease was taken.
        if !crate::intel::render::release_resident_triangle_mesh(&previous) {
            device.voxy_stream_quarantined = true;
            device.lost = true;
            return Err(VgpuError::DeviceLost);
        }
        device.memory_used = device.memory_used.saturating_sub(previous.storage_bytes);
    }
    ensure_live(device)?;
    crate::log_important!(target: "render";
        "voxy-wgpu: phase=stream-resident capacity={} bytes={} vb_gpu=0x{:X} camera_gpu=0x{:X} ib_gpu=0x{:X} args_gpu=0x{:X} uploads=dirty-ranges\n",
        capacity, charge, mesh.vertex_gpu_addr, mesh.vertex_gpu_addr + u64::from(mesh.vertex_bytes),
        mesh.index_gpu_addr, mesh.indirect_args_gpu_addr);
    Ok(mesh)
}

fn clear_voxy_stream_lease(device: &mut VirtualDevice, queue: QueueHandle, surface: SurfaceHandle) {
    if device.voxy_stream_owner == Some((queue, surface)) {
        device.voxy_stream_owner = None;
        device.voxy_stream_in_flight = false;
        if let Some((vertex, index)) = device.voxy_stream_buffers.take() {
            if let Ok(record) = lookup_buffer_mut(device, vertex) {
                record.in_flight = record.in_flight.saturating_sub(1);
            }
            if let Ok(record) = lookup_buffer_mut(device, index) {
                record.in_flight = record.in_flight.saturating_sub(1);
            }
        }
    }
}

fn clear_indexed_stream_lease(device: &mut VirtualDevice, queue: QueueHandle, surface: SurfaceHandle) {
    if let Some(lease) = device.indexed_stream.lease
        && lease.queue == queue
        && lease.surface == surface
    {
        device.indexed_stream.lease = None;
        if let Ok(record) = lookup_buffer_mut(device, lease.atlas) {
            record.in_flight = 0;
        }
    }
}

fn rollback_indexed_submission_lease(
    principal: Principal,
    device_handle: DeviceHandle,
    queue_handle: QueueHandle,
    surface_handle: SurfaceHandle,
) {
    let mut broker = BROKER.lock();
    if let Ok(device) = lookup_device_mut(&mut broker, device_handle, principal) {
        if device.voxy_stream_owner == Some((queue_handle, surface_handle)) {
            // An update may have failed before it reached resident storage.
            // Rebuild the validated snapshot on the next attempt.
            device.voxy_stream_source = None;
        }
        clear_voxy_stream_lease(device, queue_handle, surface_handle);
        clear_indexed_stream_lease(device, queue_handle, surface_handle);
        if let Ok(surface) = lookup_surface_mut(device, surface_handle)
            && surface.in_flight == 2
        {
            surface.in_flight = 1;
        }
        if let Ok(queue) = lookup_queue_mut(device, queue_handle) {
            queue.in_flight = 0;
        }
    }
}

fn rollback_shingle_device_leases(
    device: &mut VirtualDevice,
    queue_handle: QueueHandle,
    surface_handle: SurfaceHandle,
    slab_buffer: BufferHandle,
) {
    if let Ok(record) = lookup_buffer_mut(device, slab_buffer)
        && record.in_flight == 1
    {
        record.in_flight = 0;
    }
    if let Ok(surface) = lookup_surface_mut(device, surface_handle)
        && surface.in_flight == 2
    {
        surface.in_flight = 1;
    }
    if let Ok(queue) = lookup_queue_mut(device, queue_handle)
        && queue.in_flight == 1
    {
        queue.in_flight = 0;
    }
}

fn rollback_shingle_submission_lease(
    principal: Principal,
    device_handle: DeviceHandle,
    queue_handle: QueueHandle,
    surface_handle: SurfaceHandle,
    slab_buffer: BufferHandle,
) {
    let mut broker = BROKER.lock();
    if let Ok(device) = lookup_device_mut(&mut broker, device_handle, principal) {
        rollback_shingle_device_leases(device, queue_handle, surface_handle, slab_buffer);
    }
}

include!("prepared_raster.rs");

/// Undo the three in-broker reservations made before a retained frame's
/// material descriptor is fully validated. This is deliberately local to the
/// locked validation phase; later failures use the full carrier lease rollback.
fn reject_retained_submission(
    device: &mut VirtualDevice,
    mesh_handle: RetainedMeshHandle,
    surface_handle: SurfaceHandle,
    queue_handle: QueueHandle,
    error: VgpuError,
) -> VgpuError {
    if let Ok(mesh) = lookup_retained_mesh_mut(device, mesh_handle) {
        mesh.in_flight = 0;
    }
    if let Ok(surface) = lookup_surface_mut(device, surface_handle) {
        surface.in_flight = 1;
    }
    if let Ok(queue) = lookup_queue_mut(device, queue_handle) {
        queue.in_flight = 0;
    }
    error
}

fn rollback_retained_submission_lease(
    principal: Principal,
    device_handle: DeviceHandle,
    queue_handle: QueueHandle,
    surface_handle: SurfaceHandle,
    mesh_handle: RetainedMeshHandle,
) {
    let mut broker = BROKER.lock();
    if let Ok(device) = lookup_device_mut(&mut broker, device_handle, principal) {
        device.picasso_setup_in_flight = false;
        if let Ok(mesh) = lookup_retained_mesh_mut(device, mesh_handle) {
            mesh.in_flight = 0;
        }
        if let Ok(surface) = lookup_surface_mut(device, surface_handle)
            && surface.in_flight == 2
        {
            surface.in_flight = 1;
        }
        if let Ok(queue) = lookup_queue_mut(device, queue_handle) {
            queue.in_flight = 0;
        }
    }
}

pub(crate) struct Ui4SurfaceRetainedCompletion {
    pub(crate) window_id: u32,
    pub(crate) surface: SurfaceInfo,
    pub(crate) release: crate::ui4::FrameGpuRelease,
    pub(crate) point: TimelinePoint,
}

fn retire_retained_submission_lease(
    principal: Principal,
    device_handle: DeviceHandle,
    queue_handle: QueueHandle,
    surface_handle: SurfaceHandle,
    mesh_handle: RetainedMeshHandle,
    release: crate::ui4::FrameGpuRelease,
) -> Result<Ui4SurfaceRetainedCompletion, VgpuError> {
    let physical = match require_physical() {
        Ok(physical) => physical,
        Err(error) => {
            rollback_retained_submission_lease(
                principal,
                device_handle,
                queue_handle,
                surface_handle,
                mesh_handle,
            );
            return Err(error);
        }
    };
    let mut broker = BROKER.lock();
    let device = lookup_device_mut(&mut broker, device_handle, principal)?;
    ensure_live(device)?;
    let vm = match device.gpuvm {
        GpuVmBinding::Owned(vm) => vm,
        GpuVmBinding::Borrowed { .. } => return Err(VgpuError::Unsupported),
    };
    if lookup_retained_mesh(device, mesh_handle)?.in_flight != 1 {
        return Err(VgpuError::DeviceLost);
    }
    let (slot, generation) = decode_handle(surface_handle.raw())?;
    let surface_slot = device
        .surfaces
        .get_mut(slot)
        .ok_or(VgpuError::InvalidHandle)?;
    if surface_slot.generation != generation
        || surface_slot
            .record
            .as_ref()
            .is_none_or(|record| record.in_flight != 2)
    {
        return Err(VgpuError::DeviceLost);
    }
    let record = surface_slot.record.as_ref().expect("validated surface");
    let (window_id, guest_gpu, bytes, width, height, pitch) =
        (record.window_id, record.gpu, record.bytes, record.width, record.height, record.pitch);
    if physical.unmap_gpuvm(vm, guest_gpu, bytes).is_err() {
        device.picasso_setup_in_flight = false;
        device.picasso_carrier_quarantined = true;
        device.lost = true;
        return Err(VgpuError::DeviceLost);
    }
    let record = surface_slot.record.take().expect("validated surface");
    device.memory_used = device.memory_used.saturating_sub(record.bytes);
    lookup_retained_mesh_mut(device, mesh_handle)?.in_flight = 0;
    let queue = lookup_queue_mut(device, queue_handle)?;
    queue.in_flight = 0;
    queue.timeline.submitted = queue.timeline.submitted.wrapping_add(1).max(1);
    queue.timeline.completed = queue.timeline.submitted;
    queue.timeline.last_physical_serial = release.sequence();
    let point = TimelinePoint {
        queue: queue_handle,
        value: queue.timeline.submitted,
        physical_serial: release.sequence(),
        physical_publish_sequence: release.sequence(),
    };
    device.picasso_setup_in_flight = false;
    Ok(Ui4SurfaceRetainedCompletion {
        window_id,
        surface: SurfaceInfo {
            handle: surface_handle,
            bytes,
            width,
            height,
            pitch,
        },
        release,
        point,
    })
}

pub(crate) struct Ui4SurfaceClearCompletion {
    pub(crate) window_id: u32,
    pub(crate) surface: SurfaceInfo,
    pub(crate) release: crate::intel::gpgpu::GpgpuRgba8ReleaseFence,
    pub(crate) point: TimelinePoint,
}

/// Execute WebGPU's full-target render-pass clear through the mediated GPU
/// queue and retire the exact UI4 allocation. This is command semantics, not
/// a demo shader: the AOT fill kernel is the Intel implementation of
/// `LoadOp::Clear`, while shader pipelines remain a separate object class.
pub(crate) fn submit_ui4_surface_clear(
    principal: Principal,
    device_handle: DeviceHandle,
    queue_handle: QueueHandle,
    surface_handle: SurfaceHandle,
    rgba8_srgb: u32,
) -> Result<Ui4SurfaceClearCompletion, VgpuError> {
    let (window_id, phys, producer_gpu, bytes, width, height, pitch) = {
        let mut broker = BROKER.lock();
        let device = lookup_device_mut(&mut broker, device_handle, principal)?;
        ensure_live(device)?;
        if !device.capabilities.contains(Capabilities::RENDER)
            || !device.capabilities.contains(Capabilities::PRESENT)
        {
            return Err(VgpuError::PermissionDenied);
        }
        {
            let queue = lookup_queue_mut(device, queue_handle)?;
            if queue.class != QueueClass::Render || queue.in_flight != 0 {
                return Err(VgpuError::Busy);
            }
            queue.in_flight = 1;
        }
        let device_epoch = device.epoch;
        let surface = match lookup_surface_mut(device, surface_handle) {
            Ok(surface) if surface.epoch == device_epoch && surface.in_flight == 1 => surface,
            Ok(_) => {
                lookup_queue_mut(device, queue_handle)?.in_flight = 0;
                return Err(VgpuError::Busy);
            }
            Err(error) => {
                lookup_queue_mut(device, queue_handle)?.in_flight = 0;
                return Err(error);
            }
        };
        surface.in_flight = 2;
        (
            surface.window_id,
            surface.phys,
            surface.producer_gpu,
            surface.bytes,
            surface.width,
            surface.height,
            surface.pitch,
        )
    };

    let surface = crate::intel::gpgpu::GpgpuRgba8Surface::new(
        phys,
        producer_gpu,
        bytes,
        width,
        height,
        pitch,
    )
    .ok_or(VgpuError::Unsupported)?;
    let fill = crate::intel::gpgpu::fill_rect_rgba8_stats(surface, surface.bounds(), rgba8_srgb);
    let release = (fill.submits == 1)
        .then(|| crate::intel::gpgpu::release_rgba8_surface_for_scanout(surface))
        .filter(|release| release.ok)
        .and_then(|release| release.release);
    let Some(release) = release else {
        // A failed retirement is ambiguous: hardware may have accepted work.
        // Preserve every mapping and make the device fail-closed rather than
        // recycling an allocation that the GPU could still reference.
        let mut broker = BROKER.lock();
        if let Ok(device) = lookup_device_mut(&mut broker, device_handle, principal) {
            device.lost = true;
            if let Ok(queue) = lookup_queue_mut(device, queue_handle) {
                queue.in_flight = 0;
                queue.timeline.failures = queue.timeline.failures.saturating_add(1);
            }
            if let Ok(surface) = lookup_surface_mut(device, surface_handle) {
                surface.in_flight = 3;
            }
        }
        return Err(VgpuError::DeviceLost);
    };

    let physical = require_physical()?;
    let mut broker = BROKER.lock();
    let device = lookup_device_mut(&mut broker, device_handle, principal)?;
    ensure_live(device)?;
    let vm = match device.gpuvm {
        GpuVmBinding::Owned(vm) => vm,
        GpuVmBinding::Borrowed { .. } => return Err(VgpuError::Unsupported),
    };
    let (slot, generation) = decode_handle(surface_handle.raw())?;
    let surface_slot = device
        .surfaces
        .get_mut(slot)
        .ok_or(VgpuError::InvalidHandle)?;
    if surface_slot.generation != generation
        || surface_slot
            .record
            .as_ref()
            .is_none_or(|record| record.in_flight != 2)
    {
        return Err(VgpuError::DeviceLost);
    }
    let guest_gpu = surface_slot.record.as_ref().expect("validated surface").gpu;
    physical.unmap_gpuvm(vm, guest_gpu, bytes)?;
    let record = surface_slot.record.take().expect("validated surface");
    device.memory_used = device.memory_used.saturating_sub(record.bytes);
    let queue = lookup_queue_mut(device, queue_handle)?;
    queue.in_flight = 0;
    queue.timeline.submitted = queue.timeline.submitted.wrapping_add(1).max(1);
    queue.timeline.completed = queue.timeline.submitted;
    queue.timeline.last_physical_serial = release.sequence();
    let point = TimelinePoint {
        queue: queue_handle,
        value: queue.timeline.submitted,
        physical_serial: release.sequence(),
        physical_publish_sequence: release.sequence(),
    };
    Ok(Ui4SurfaceClearCompletion {
        window_id,
        surface: SurfaceInfo {
            handle: surface_handle,
            bytes,
            width,
            height,
            pitch,
        },
        release,
        point,
    })
}

pub(crate) fn discard_ui4_surface(
    principal: Principal,
    device_handle: DeviceHandle,
    surface_handle: SurfaceHandle,
) -> Result<(u32, SurfaceInfo), VgpuError> {
    let physical = require_physical()?;
    let mut broker = BROKER.lock();
    let device = lookup_device_mut(&mut broker, device_handle, principal)?;
    ensure_live(device)?;
    let (slot, generation) = decode_handle(surface_handle.raw())?;
    let surface_slot = device
        .surfaces
        .get_mut(slot)
        .ok_or(VgpuError::InvalidHandle)?;
    if surface_slot.generation != generation {
        return Err(VgpuError::InvalidHandle);
    }
    let record = surface_slot
        .record
        .as_ref()
        .ok_or(VgpuError::InvalidHandle)?;
    if record.epoch != device.epoch || record.in_flight != 1 {
        return Err(VgpuError::Busy);
    }
    let vm = match device.gpuvm {
        GpuVmBinding::Owned(vm) => vm,
        GpuVmBinding::Borrowed { .. } => return Err(VgpuError::Unsupported),
    };
    physical.unmap_gpuvm(vm, record.gpu, record.bytes)?;
    let record = surface_slot
        .record
        .take()
        .expect("validated vgpu UI4 surface");
    device.memory_used = device.memory_used.saturating_sub(record.bytes);
    Ok((
        record.window_id,
        SurfaceInfo {
            handle: surface_handle,
            bytes: record.bytes,
            width: record.width,
            height: record.height,
            pitch: record.pitch,
        },
    ))
}

pub(crate) fn create_queue(
    principal: Principal,
    device_handle: DeviceHandle,
    class: QueueClass,
) -> Result<QueueHandle, VgpuError> {
    let mut broker = BROKER.lock();
    let device = lookup_device_mut(&mut broker, device_handle, principal)?;
    ensure_live(device)?;
    if !device.capabilities.contains(Capabilities::QUEUE)
        || !device.capabilities.contains(class.capability())
    {
        return Err(VgpuError::PermissionDenied);
    }
    if device
        .queues
        .iter()
        .filter(|slot| slot.record.is_some())
        .count()
        >= device.quota.queues
    {
        return Err(VgpuError::QuotaExceeded);
    }
    Ok(insert_queue(
        device,
        QueueRecord {
            class,
            timeline: TimelineStatus::default(),
            failed_points: Vec::new(),
            in_flight: 0,
            shingle_pending: Vec::new(),
        },
    ))
}

pub(crate) fn destroy_queue(
    principal: Principal,
    device_handle: DeviceHandle,
    queue_handle: QueueHandle,
) -> Result<(), VgpuError> {
    reconcile_shingle_completions();
    let mut broker = BROKER.lock();
    let device = lookup_device_mut(&mut broker, device_handle, principal)?;
    ensure_live(device)?;
    if device
        .contexts
        .iter()
        .any(|binding| binding.queue == queue_handle)
        || lookup_queue(device, queue_handle)?.in_flight != 0
        || !lookup_queue(device, queue_handle)?.shingle_pending.is_empty()
    {
        return Err(VgpuError::Busy);
    }
    let (slot, generation) = decode_handle(queue_handle.raw())?;
    let queue_slot = device
        .queues
        .get_mut(slot)
        .ok_or(VgpuError::InvalidHandle)?;
    if queue_slot.generation != generation || queue_slot.record.is_none() {
        return Err(VgpuError::InvalidHandle);
    }
    queue_slot.record.take();
    Ok(())
}

/// Submit an ABI/control-path no-op. It validates device/queue ownership and
/// timeline behavior but deliberately does not claim GPU execution.
pub(crate) fn submit_control_nop(
    principal: Principal,
    device_handle: DeviceHandle,
    queue_handle: QueueHandle,
) -> Result<TimelinePoint, VgpuError> {
    let mut broker = BROKER.lock();
    let device = lookup_device_mut(&mut broker, device_handle, principal)?;
    ensure_live(device)?;
    let queue = lookup_queue_mut(device, queue_handle)?;
    if queue.in_flight != 0 {
        return Err(VgpuError::Busy);
    }
    queue.timeline.submitted = queue.timeline.submitted.wrapping_add(1).max(1);
    queue.timeline.completed = queue.timeline.submitted;
    Ok(TimelinePoint {
        queue: queue_handle,
        value: queue.timeline.submitted,
        physical_serial: 0,
        physical_publish_sequence: 0,
    })
}

fn validate_vvideo_slice(
    device: &VirtualDevice,
    slice: BufferSlice,
    required_bytes: usize,
    required_usage: u32,
) -> Result<PhysicalBufferSlice, VgpuError> {
    if slice.bytes < required_bytes {
        return Err(VgpuError::Unsupported);
    }
    let record = lookup_buffer(device, slice.buffer)?;
    if record.epoch != device.epoch || record.in_flight != 0 {
        return Err(VgpuError::Busy);
    }
    if record.usage & required_usage != required_usage {
        return Err(VgpuError::PermissionDenied);
    }
    if !matches!(&record.backing, BufferBacking::GuestPages { .. }) {
        return Err(VgpuError::PermissionDenied);
    }
    let end = slice
        .offset
        .checked_add(slice.bytes)
        .ok_or(VgpuError::Unsupported)?;
    if end > record.bytes {
        return Err(VgpuError::Unsupported);
    }
    Ok(PhysicalBufferSlice {
        gpu: record.gpu + slice.offset as u64,
        bytes: slice.bytes,
    })
}

pub(crate) fn timeline_status(
    principal: Principal,
    device_handle: DeviceHandle,
    queue_handle: QueueHandle,
) -> Result<TimelineStatus, VgpuError> {
    reconcile_shingle_completions();
    let broker = BROKER.lock();
    let device = lookup_device(&broker, device_handle, principal)?;
    ensure_live(device)?;
    Ok(lookup_queue(device, queue_handle)?.timeline)
}

pub(crate) fn wait_timeline(
    principal: Principal,
    device_handle: DeviceHandle,
    queue_handle: QueueHandle,
    value: u64,
) -> Result<(), VgpuError> {
    let status = timeline_status(principal, device_handle, queue_handle)?;
    if status.completed >= value {
        Ok(())
    } else {
        Err(VgpuError::NotComplete)
    }
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub(crate) enum TimelinePointStatus {
    Pending,
    Complete,
    Failed,
}

/// Query one exact point on an adopted kernel queue.
pub(crate) fn kernel_point_status(
    client: KernelClient,
    point: TimelinePoint,
) -> Result<TimelinePointStatus, VgpuError> {
    let broker = BROKER.lock();
    let (_, device) =
        find_device_by_principal(&broker, client.principal()).ok_or(VgpuError::InvalidHandle)?;
    ensure_live(device)?;
    let queue_handle =
        find_queue_by_class(device, client.queue_class()).ok_or(VgpuError::InvalidHandle)?;
    if queue_handle != point.queue {
        return Err(VgpuError::InvalidHandle);
    }
    point_status(lookup_queue(device, queue_handle)?, point)
}

/// Admit one already-prepared kernel LRC through its privileged virtual
/// device, then through the physical GuC scheduler.
/// DECONSTRUCT AFTER THE CATCH: mark Render0's opposite lock order at the
/// broker acquisition, before the context can reach GuC.
pub(crate) fn submit_kernel_context(
    client: KernelClient,
    descriptor: PhysicalContextDescriptor,
) -> Result<TimelinePoint, VgpuError> {
    if !client.accepts_engine(descriptor.engine) || descriptor.gpuvm_root_phys == 0 {
        return Err(VgpuError::PermissionDenied);
    }
    let physical = require_physical()?;
    let mut render_probe = super::render0_lock_watchdog::render_broker_wait(
        super::render0_lock_watchdog::RenderBroker::Submit,
    );
    let mut broker = BROKER.lock();
    render_probe.acquired();

    // GuC's registration key includes the engine, but HWLRCA is still a global
    // graphics address naming physical context backing. Reject another broker
    // principal claiming that backing on any engine, or claiming the same
    // PPGTT root: different scheduler tokens must never alias storage.
    let context_identity_claimed_elsewhere = broker.devices.iter().any(|slot| {
        let Some(other) = slot.record.as_ref() else {
            return false;
        };
        other.principal != client.principal()
            && other.kernel_context_capability.is_some_and(|bound| {
                bound.gpuvm_root_phys == descriptor.gpuvm_root_phys
                    || (bound.hwlrca_lo == descriptor.hwlrca_lo
                        && bound.hwlrca_hi == descriptor.hwlrca_hi)
            })
    });
    if context_identity_claimed_elsewhere {
        return Err(VgpuError::PermissionDenied);
    }

    let device_handle = ensure_kernel_device(&mut broker, client, descriptor.gpuvm_root_phys)?;
    let (queue_handle, existing_context) = {
        let device = lookup_device_mut(&mut broker, device_handle, client.principal())?;
        ensure_live(device)?;
        let queue_handle = ensure_kernel_queue(device, client.queue_class())?;
        let context = if let Some(bound) = device.kernel_context_capability {
            if bound != descriptor {
                // A kernel principal is not a bag of interchangeable contexts.
                // Rebinding any component would silently couple unrelated LRC
                // storage or address spaces through one software identity.
                return Err(VgpuError::PermissionDenied);
            }
            let Some(binding) = device.contexts.first() else {
                // A bound descriptor with no retained physical registration is
                // a quarantined identity, never permission to recycle backing.
                return Err(VgpuError::DeviceLost);
            };
            if binding.queue != queue_handle || binding.descriptor != descriptor {
                return Err(VgpuError::DeviceLost);
            }
            Some(binding.context)
        } else {
            if !device.contexts.is_empty() {
                return Err(VgpuError::DeviceLost);
            }
            if device.contexts.len() >= device.quota.contexts {
                return Err(VgpuError::QuotaExceeded);
            }
            None
        };
        (queue_handle, context)
    };

    let mut fault_service = PhysicalFaultServiceResult::default();
    let context = if let Some(context) = existing_context {
        context
    } else {
        let context = match physical.register_context(descriptor, client.physical_priority()) {
            Ok(context) => context,
            Err(error) => {
                // A rejected return does not prove REGISTER was never
                // published; policy enqueue or a queued CAT can fail after
                // firmware accepted the ID. Bind the immutable descriptor and
                // quarantine its storage even without a returned token.
                if let Ok(device) =
                    lookup_device_mut(&mut broker, device_handle, client.principal())
                {
                    device.kernel_context_capability = Some(descriptor);
                    device.lost = true;
                }
                service_physical_gpu_faults_locked(&mut broker, physical, &mut fault_service);
                drop(broker);
                finish_physical_gpu_fault_service(fault_service);
                return Err(error.into());
            }
        };
        let binding_inserted =
            match lookup_device_mut(&mut broker, device_handle, client.principal()) {
                Ok(device) => {
                    device.contexts.push(ContextBinding {
                        queue: queue_handle,
                        descriptor,
                        context,
                    });
                    device.kernel_context_capability = Some(descriptor);
                    true
                }
                Err(_) => false,
            };

        // REGISTER may itself ingest a queued CAT event. Publish the returned
        // token into the broker map first, then classify that event before any
        // SUBMIT can cross the same ownership boundary.
        service_physical_gpu_faults_locked(&mut broker, physical, &mut fault_service);
        if !binding_inserted {
            // A successful physical registration without a durable owner map
            // cannot be recovered by guessing which tenant owns the token.
            record_physical_device_loss_locked(&mut broker, &mut fault_service, 0);
            drop(broker);
            finish_physical_gpu_fault_service(fault_service);
            return Err(VgpuError::DeviceLost);
        }
        let current_lost = broker.physical_lost
            || match lookup_device(&broker, device_handle, client.principal()) {
                Ok(device) => device.lost,
                Err(_) => true,
            };
        if current_lost {
            drop(broker);
            finish_physical_gpu_fault_service(fault_service);
            return Err(VgpuError::DeviceLost);
        }
        context
    };

    // Record accepted work before servicing G2H so an immediately reported
    // CAT marks this exact virtual point failed rather than losing its fence.
    let submitted = match physical.submit_context(context) {
        Ok(submission) => match lookup_device_mut(&mut broker, device_handle, client.principal())
            .and_then(|device| lookup_queue_mut(device, queue_handle))
        {
            Ok(queue) => {
                queue.timeline.submitted = queue.timeline.submitted.wrapping_add(1).max(1);
                queue.timeline.last_physical_serial = submission.serial;
                Ok(TimelinePoint {
                    queue: queue_handle,
                    value: queue.timeline.submitted,
                    physical_serial: submission.serial,
                    physical_publish_sequence: submission.scheduler_publish_sequence,
                })
            }
            Err(error) => Err(error),
        },
        Err(error) => {
            if let Ok(queue) = lookup_device_mut(&mut broker, device_handle, client.principal())
                .and_then(|device| lookup_queue_mut(device, queue_handle))
            {
                queue.timeline.failures = queue.timeline.failures.saturating_add(1);
            }
            Err(error.into())
        }
    };
    service_physical_gpu_faults_locked(&mut broker, physical, &mut fault_service);
    let current_lost = broker.physical_lost
        || match lookup_device(&broker, device_handle, client.principal()) {
            Ok(device) => device.lost,
            Err(_) => true,
        };
    let submitted = if current_lost {
        Err(VgpuError::DeviceLost)
    } else {
        submitted
    };
    drop(broker);
    finish_physical_gpu_fault_service(fault_service);
    submitted
}

/// Register and submit the immutable RendererN carrier for one VMX Picasso
/// device.  Render state never owns an untracked GuC token: this broker edge
/// revalidates the device generation, owned GPUVM root and lease before the
/// physical scheduler sees the descriptor, and retains the exact token for
/// device-close teardown/fault attribution.
pub(crate) fn submit_picasso_carrier_context(
    lease: crate::intel::render::PicassoCarrierLease,
    descriptor: PhysicalContextDescriptor,
) -> Result<crate::gpu::physical::PhysicalSubmission, VgpuError> {
    if !crate::intel::render::picasso_carrier_descriptor_matches(lease, descriptor) {
        return Err(VgpuError::PermissionDenied);
    }
    let physical = require_physical()?;
    let handle = DeviceHandle::from_raw(lease.device_raw());
    let (owner_slot, owner_generation) = decode_handle(handle.raw())?;
    let mut broker = BROKER.lock();
    let mut fault_service = PhysicalFaultServiceResult::default();
    let identity_collision = broker.devices.iter().enumerate().any(|(slot, entry)| {
        if slot == owner_slot {
            return false;
        }
        let Some(other) = entry.record.as_ref() else {
            return false;
        };
        other.contexts.iter().any(|binding| {
            binding.descriptor == descriptor
                || binding.descriptor.gpuvm_root_phys == descriptor.gpuvm_root_phys
                || (binding.descriptor.hwlrca_lo == descriptor.hwlrca_lo
                    && binding.descriptor.hwlrca_hi == descriptor.hwlrca_hi)
        }) || other.kernel_context_capability.is_some_and(|bound| {
            bound == descriptor
                || bound.gpuvm_root_phys == descriptor.gpuvm_root_phys
                || (bound.hwlrca_lo == descriptor.hwlrca_lo
                    && bound.hwlrca_hi == descriptor.hwlrca_hi)
        })
    });
    if identity_collision {
        return Err(VgpuError::PermissionDenied);
    }
    let (queue, existing) = {
        let device = broker
            .devices
            .get_mut(owner_slot)
            .filter(|entry| entry.generation == owner_generation)
            .and_then(|entry| entry.record.as_mut())
            .ok_or(VgpuError::InvalidHandle)?;
        ensure_live(device)?;
        if device.epoch != lease.epoch()
            || device.picasso_carrier != Some(lease)
            || device.picasso_carrier_quarantined
            || !device.capabilities.contains(Capabilities::RENDER)
        {
            return Err(VgpuError::DeviceLost);
        }
        let GpuVmBinding::Owned(vm) = device.gpuvm else {
            return Err(VgpuError::PermissionDenied);
        };
        if vm != lease.gpuvm() || physical.gpuvm_root_phys(vm).ok() != Some(lease.root_phys()) {
            device.lost = true;
            return Err(VgpuError::DeviceLost);
        }
        let queue =
            find_queue_by_class(device, QueueClass::Render).ok_or(VgpuError::InvalidHandle)?;
        let existing = device
            .contexts
            .iter()
            .find(|binding| binding.descriptor == descriptor)
            .map(|binding| binding.context);
        if device
            .contexts
            .iter()
            .any(|binding| binding.descriptor != descriptor)
        {
            // A Phase-1 VMX Picasso device has exactly one carrier context.
            // A second descriptor would make close/fault containment unable
            // to prove which mutable carrier backing it owns.
            return Err(VgpuError::DeviceLost);
        }
        if existing.is_none() && device.contexts.len() >= device.quota.contexts {
            return Err(VgpuError::QuotaExceeded);
        }
        (queue, existing)
    };
    let context = match existing {
        Some(context) => context,
        None => {
            let context = match physical.register_context(
                descriptor,
                crate::gpu::physical::PhysicalContextPriority::KernelNormal,
            ) {
                Ok(context) => context,
                Err(error) => {
                    // REGISTER is an ambiguous GuC boundary.  The lease is
                    // already immutable, so keep the VMX generation lost
                    // rather than permitting a second descriptor attempt.
                    if let Some(device) = broker
                        .devices
                        .get_mut(owner_slot)
                        .filter(|entry| entry.generation == owner_generation)
                        .and_then(|entry| entry.record.as_mut())
                    {
                        device.picasso_carrier_quarantined = true;
                        device.lost = true;
                    }
                    service_physical_gpu_faults_locked(&mut broker, physical, &mut fault_service);
                    drop(broker);
                    finish_physical_gpu_fault_service(fault_service);
                    return Err(error.into());
                }
            };
            let device = broker
                .devices
                .get_mut(owner_slot)
                .filter(|entry| entry.generation == owner_generation)
                .and_then(|entry| entry.record.as_mut())
                .ok_or(VgpuError::DeviceLost)?;
            if device.epoch != lease.epoch() || device.picasso_carrier != Some(lease) {
                device.lost = true;
                return Err(VgpuError::DeviceLost);
            }
            device.contexts.push(ContextBinding {
                queue,
                descriptor,
                context,
            });
            // The durable ownership map must exist before servicing a CAT
            // that arrived with REGISTER; otherwise this exact carrier would
            // degrade into an unattributed device-loss event.
            service_physical_gpu_faults_locked(&mut broker, physical, &mut fault_service);
            if broker.physical_lost
                || broker
                    .devices
                    .get(owner_slot)
                    .and_then(|entry| entry.record.as_ref())
                    .is_none_or(|device| device.lost)
            {
                if let Some(device) = broker
                    .devices
                    .get_mut(owner_slot)
                    .filter(|entry| entry.generation == owner_generation)
                    .and_then(|entry| entry.record.as_mut())
                {
                    device.picasso_carrier_quarantined = true;
                    device.lost = true;
                }
                drop(broker);
                finish_physical_gpu_fault_service(fault_service);
                return Err(VgpuError::DeviceLost);
            }
            context
        }
    };
    let submitted = match physical.submit_context(context) {
        Ok(submission) => Ok(submission),
        Err(error) => {
            if let Ok((slot, generation)) = decode_handle(handle.raw())
                && let Some(device) = broker
                    .devices
                    .get_mut(slot)
                    .filter(|entry| entry.generation == generation)
                    .and_then(|entry| entry.record.as_mut())
            {
                device.picasso_carrier_quarantined = true;
                device.lost = true;
            }
            Err(error.into())
        }
    };
    service_physical_gpu_faults_locked(&mut broker, physical, &mut fault_service);
    let lost = broker.physical_lost
        || broker
            .devices
            .get(decode_handle(handle.raw())?.0)
            .and_then(|entry| entry.record.as_ref())
            .is_none_or(|device| device.lost);
    if lost {
        if let Some(device) = broker
            .devices
            .get_mut(owner_slot)
            .filter(|entry| entry.generation == owner_generation)
            .and_then(|entry| entry.record.as_mut())
        {
            device.picasso_carrier_quarantined = true;
            device.lost = true;
        }
    }
    drop(broker);
    finish_physical_gpu_fault_service(fault_service);
    if lost {
        Err(VgpuError::DeviceLost)
    } else {
        submitted
    }
}

/// Quarantine the exact VMX generation after an ambiguous carrier publish.
/// Context destruction remains device-close work while the broker binding is
/// still visible, preserving fault ownership and GPUVM teardown order.
pub(crate) fn quarantine_picasso_carrier(lease: crate::intel::render::PicassoCarrierLease) {
    let handle = DeviceHandle::from_raw(lease.device_raw());
    let Ok((slot, generation)) = decode_handle(handle.raw()) else {
        return;
    };
    let mut broker = BROKER.lock();
    if let Some(device) = broker
        .devices
        .get_mut(slot)
        .filter(|entry| entry.generation == generation)
        .and_then(|entry| entry.record.as_mut())
        && device.epoch == lease.epoch()
        && device.picasso_carrier == Some(lease)
    {
        device.picasso_carrier_quarantined = true;
        device.lost = true;
    }
}

/// Retire one exact serialized kernel submission after its hardware
/// marker/fence has been observed (or has definitively failed).
/// DECONSTRUCT AFTER THE CATCH: distinguish waiting to retire from waiting
/// to submit even when GPU work has already completed.
pub(crate) fn complete_kernel_submission(
    client: KernelClient,
    point: TimelinePoint,
    completed: bool,
) -> Option<TimelinePoint> {
    let mut render_probe = super::render0_lock_watchdog::render_broker_wait(
        super::render0_lock_watchdog::RenderBroker::Retire,
    );
    let mut broker = BROKER.lock();
    render_probe.acquired();
    let principal = client.principal();
    let (_, device) = find_device_mut_by_principal(&mut broker, principal)?;
    let queue_handle = find_queue_by_class(device, client.queue_class())?;
    if queue_handle != point.queue || point.value == 0 {
        return None;
    }
    let queue = lookup_queue_mut(device, queue_handle).ok()?;
    if point.value > queue.timeline.submitted {
        return None;
    }
    if queue.timeline.completed < point.value {
        queue.timeline.completed = point.value;
        if !completed {
            queue.timeline.failures = queue.timeline.failures.saturating_add(1);
            if !queue.failed_points.contains(&point.value) {
                queue.failed_points.push(point.value);
            }
        }
    }
    Some(TimelinePoint {
        queue: queue_handle,
        value: point.value,
        physical_serial: point.physical_serial,
        physical_publish_sequence: point.physical_publish_sequence,
    })
}

pub(crate) fn kernel_timeline(client: KernelClient) -> Option<TimelineStatus> {
    let broker = BROKER.lock();
    let (_, device) = find_device_by_principal(&broker, client.principal())?;
    let queue = find_queue_by_class(device, client.queue_class())?;
    lookup_queue(device, queue).ok().map(|queue| queue.timeline)
}

/// Whether a backend may mutate this client's persistent submission storage.
/// An unseen client is eligible for first-time allocation; a quarantined or
/// partially destroyed capability is permanently non-reusable until reboot.
pub(crate) fn kernel_context_storage_reusable(client: KernelClient) -> bool {
    let broker = BROKER.lock();
    if broker.physical_lost {
        return false;
    }
    let Some((_, device)) = find_device_by_principal(&broker, client.principal()) else {
        return true;
    };
    !device.lost
        && match device.kernel_context_capability {
            None => device.contexts.is_empty(),
            Some(identity) => {
                device.contexts.len() == 1 && device.contexts[0].descriptor == identity
            }
        }
}

/// Result of containing one failed privileged kernel client.
///
/// The client's allocations and GPUVM deliberately remain owned by the
/// broker. A context that timed out may still have late writes in flight, so
/// none of its address space may be recycled until a full device reset.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct KernelClientIsolation {
    pub(crate) device_found: bool,
    pub(crate) contexts_disabled: usize,
    pub(crate) contexts_retained: usize,
}

/// Contain one failed kernel consumer without declaring the physical GPU, or
/// any other virtual device, lost.
///
/// Successful GuC context destruction disables scheduling before
/// deregistration. Failed destructions remain bound in the lost virtual device
/// so their IDs and backing storage cannot be reused unsafely.
/// DECONSTRUCT AFTER THE CATCH: detect the same Render0 lock order when a
/// failed submission enters containment.
pub(crate) fn isolate_kernel_context(client: KernelClient) -> KernelClientIsolation {
    let physical = physical_device();
    let mut render_probe = super::render0_lock_watchdog::render_broker_wait(
        super::render0_lock_watchdog::RenderBroker::Isolate,
    );
    let mut broker = BROKER.lock();
    render_probe.acquired();
    let Some((handle, _)) = find_device_by_principal(&broker, client.principal()) else {
        // Isolation can race the interval after executor reservation but before
        // the first broker device is published. Fence that client in the
        // executor even when there is no physical context to tear down yet.
        drop(broker);
        crate::gpu::executor::notify_kernel_client_lost(client);
        return KernelClientIsolation::default();
    };
    let device = lookup_device_mut(&mut broker, handle, client.principal())
        .expect("principal lookup returned an invalid vGPU handle");
    device.lost = true;
    let mut report = KernelClientIsolation {
        device_found: true,
        ..KernelClientIsolation::default()
    };
    let Some(physical) = physical else {
        report.contexts_retained = device.contexts.len();
        drop(broker);
        crate::gpu::executor::notify_kernel_client_lost(client);
        return report;
    };

    let mut fault_service = PhysicalFaultServiceResult::default();
    // Isolation is itself a sticky loss boundary, even when no CAT record was
    // involved. Wake every fence for this client after releasing BROKER.
    fault_service.push_client(client);
    match destroy_device_contexts_locked(
        &mut broker,
        physical,
        handle,
        client.principal(),
        &mut fault_service,
    ) {
        Ok(destroyed) => report.contexts_disabled = destroyed,
        Err(_) => {
            // The helper retains every context whose firmware lifecycle or
            // fault attribution is incomplete, keeping its ID and backing from
            // becoming a late-write alias.
            report.contexts_retained = lookup_device(&broker, handle, client.principal())
                .map(|device| device.contexts.len())
                .unwrap_or(0);
        }
    }
    drop(broker);
    finish_physical_gpu_fault_service(fault_service);
    report
}

/// Compatibility name for callers whose lane and context are synonymous.
/// The immutable capability rule guarantees that one `KernelClient` owns at
/// most one physical context, so this never expands recovery to an engine or
/// another client.
pub(crate) fn isolate_kernel_client(client: KernelClient) -> KernelClientIsolation {
    isolate_kernel_context(client)
}

const fn kernel_client_for_principal(principal: Principal) -> Option<KernelClient> {
    match principal {
        Principal::KernelRender => Some(KernelClient::Render),
        Principal::KernelRender1 => Some(KernelClient::Render1),
        Principal::KernelRender2 => Some(KernelClient::Render2),
        Principal::KernelGpgpuSystem => Some(KernelClient::GpgpuSystem),
        Principal::KernelGpgpuFont => Some(KernelClient::GpgpuFont),
        Principal::KernelGpgpuExecution => Some(KernelClient::GpgpuExecution),
        Principal::KernelGpgpuEditLife => Some(KernelClient::GpgpuEditLife),
        Principal::KernelGpgpuCodec => Some(KernelClient::GpgpuCodec),
        Principal::KernelLfm25 => Some(KernelClient::Lfm25),
        Principal::KernelUi4Compositor => Some(KernelClient::Ui4Compositor),
        Principal::KernelVcpy => Some(KernelClient::Vcpy),
        Principal::HostRuntime | Principal::HullGuest(_) | Principal::RuntimeTest(_) => None,
    }
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
struct PhysicalContextFaultIsolation {
    bindings_found: usize,
    devices_lost: usize,
    timelines_failed: usize,
    engine_mismatches: usize,
    ownership_corrupt: bool,
    clients: Vec<KernelClient>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct RecordedPhysicalContextFault {
    context: PhysicalContextHandle,
    engine: super::physical::PhysicalEngineId,
    mediated: bool,
    kind: PhysicalContextFaultKind,
    hw_type: Option<u32>,
    report: PhysicalContextFaultIsolation,
    acknowledged: bool,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
struct PhysicalFaultServiceResult {
    clients: Vec<KernelClient>,
    exact_reports: Vec<RecordedPhysicalContextFault>,
    global_report: Option<(u64, u64)>,
}

impl PhysicalFaultServiceResult {
    fn push_client(&mut self, client: KernelClient) {
        if !self.clients.contains(&client) {
            self.clients.push(client);
        }
    }
}

fn record_physical_device_loss_locked(
    broker: &mut Broker,
    result: &mut PhysicalFaultServiceResult,
    unattributed_events: u64,
) {
    let (epoch, newly_lost, affected) = mark_physical_device_lost_locked(broker);
    for client in affected {
        result.push_client(client);
    }
    if newly_lost {
        result.global_report = Some((epoch, unattributed_events));
    }
}

const fn physical_fault_ownership_is_exact(
    mediated: bool,
    bindings_found: usize,
    engine_mismatches: usize,
) -> bool {
    if mediated {
        bindings_found == 1 && engine_mismatches == 0
    } else {
        bindings_found == 0
    }
}

const _: () = {
    assert!(physical_fault_ownership_is_exact(true, 1, 0));
    assert!(physical_fault_ownership_is_exact(false, 0, 0));
    assert!(!physical_fault_ownership_is_exact(true, 0, 0));
    assert!(!physical_fault_ownership_is_exact(true, 2, 0));
    assert!(!physical_fault_ownership_is_exact(true, 1, 1));
    assert!(!physical_fault_ownership_is_exact(false, 1, 0));
};

/// Mark only the mediated owner of one generation-tagged physical context as
/// lost. This helper owns no GuC/backend calls, so `BROKER` is never nested
/// with the physical context registry.
fn mark_physical_context_faulted(
    broker: &mut Broker,
    context: PhysicalContextHandle,
    engine: super::physical::PhysicalEngineId,
    mediated: bool,
) -> PhysicalContextFaultIsolation {
    let mut report = PhysicalContextFaultIsolation::default();

    // Classify the ownership map before changing any tenant. A physical token
    // registered through this boundary must have exactly one matching broker
    // binding and engine. A direct backend token must have none. Anything else
    // is ownership corruption and requires global loss, never a guessed owner.
    for slot in &broker.devices {
        let Some(device) = slot.record.as_ref() else {
            continue;
        };
        for binding in &device.contexts {
            if binding.context != context {
                continue;
            }
            report.bindings_found = report.bindings_found.saturating_add(1);
            if binding.descriptor.engine != engine {
                report.engine_mismatches = report.engine_mismatches.saturating_add(1);
            }
        }
    }
    if !physical_fault_ownership_is_exact(mediated, report.bindings_found, report.engine_mismatches)
    {
        report.ownership_corrupt = true;
        return report;
    }
    if !mediated {
        return report;
    }

    for slot in &mut broker.devices {
        let Some(device) = slot.record.as_mut() else {
            continue;
        };
        let matching_bindings: Vec<(QueueHandle, bool)> = device
            .contexts
            .iter()
            .filter(|binding| binding.context == context)
            .map(|binding| (binding.queue, binding.descriptor.engine == engine))
            .collect();
        if matching_bindings.is_empty() {
            continue;
        }
        if let Some(client) = kernel_client_for_principal(device.principal)
            && !report.clients.contains(&client)
        {
            report.clients.push(client);
        }
        if device.lost {
            continue;
        }
        device.lost = true;
        report.devices_lost = report.devices_lost.saturating_add(1);
        for (index, (queue_handle, _)) in matching_bindings.iter().copied().enumerate() {
            if matching_bindings[..index]
                .iter()
                .any(|(previous, _)| *previous == queue_handle)
            {
                continue;
            }
            let Ok(queue) = lookup_queue_mut(device, queue_handle) else {
                continue;
            };
            if queue.timeline.completed < queue.timeline.submitted {
                queue.timeline.failures = queue.timeline.failures.saturating_add(1);
                let first_failed = queue.timeline.completed.saturating_add(1);
                for failed_point in first_failed..=queue.timeline.submitted {
                    if !queue.failed_points.contains(&failed_point) {
                        queue.failed_points.push(failed_point);
                    }
                }
                report.timelines_failed = report.timelines_failed.saturating_add(1);
            }
        }
    }
    report
}

/// Drain and classify every pending physical fault while the broker ownership
/// map is stable. Callers must release `BROKER` before delivering executor
/// notifications collected in `result`.
fn service_physical_gpu_faults_locked(
    broker: &mut Broker,
    physical: &'static dyn PhysicalGpuDevice,
    result: &mut PhysicalFaultServiceResult,
) {
    for fault in physical.fault_snapshot() {
        match fault {
            PhysicalGpuFault::Context {
                context,
                engine,
                mediated,
                kind,
                hw_type,
            } => {
                let report = mark_physical_context_faulted(broker, context, engine, mediated);
                for client in report.clients.iter().copied() {
                    result.push_client(client);
                }
                if report.ownership_corrupt {
                    record_physical_device_loss_locked(broker, result, 0);
                }
                let acknowledged = physical.acknowledge_context_fault(context);
                result.exact_reports.push(RecordedPhysicalContextFault {
                    context,
                    engine,
                    mediated,
                    kind,
                    hw_type,
                    report,
                    acknowledged,
                });
            }
            PhysicalGpuFault::UnattributedFault { events } => {
                record_physical_device_loss_locked(broker, result, events);
            }
        }
    }
}

fn finish_physical_gpu_fault_service(result: PhysicalFaultServiceResult) {
    for client in result.clients {
        crate::gpu::executor::notify_kernel_client_lost(client);
    }
    if let Some((epoch, events)) = result.global_report {
        crate::log_error!(
            target: "gpgpu";
            "vgpu: physical-device-lost=1 epoch={} unattributed_fault_events={} action=reject-all-devices-until-reset\n",
            epoch,
            events,
        );
    }
    for recorded in result.exact_reports {
        let RecordedPhysicalContextFault {
            context,
            engine,
            mediated,
            kind,
            hw_type,
            report,
            acknowledged,
        } = recorded;
        crate::log_error!(
            target: "gpgpu";
            "vgpu: physical-context-fault={} token=0x{:X} engine={:?}:{} mediated={} hw_type=0x{:08X} bindings_found={} devices_lost={} timelines_failed={} engine_mismatches={} ownership_corrupt={} action=quarantine-owner-and-backing hardware_lifecycle=retain-until-reset\n",
            kind.name(),
            context.raw(),
            engine.class,
            engine.instance,
            mediated as u8,
            hw_type.unwrap_or(u32::MAX),
            report.bindings_found,
            report.devices_lost,
            report.timelines_failed,
            report.engine_mismatches,
            report.ownership_corrupt as u8,
        );
        if !acknowledged {
            crate::log_warn!(
                target: "gpgpu";
                "vgpu: physical-context-fault ack=0 token=0x{:X} action=retain-and-retry\n",
                context.raw(),
            );
        }
    }
}

// DECONSTRUCT AFTER THE CATCH: record whether the BSP also reaches the
// broker wait, since it shares its executor with networking and TCP logs.
fn service_physical_gpu_faults_once() {
    let Some(physical) = physical_device() else {
        return;
    };
    // Canonical ownership order is BROKER -> physical/GuC. Holding the broker
    // across snapshot, classification, and acknowledgement prevents any CPU
    // from beginning a new lease in the middle of fault attribution.
    let mut fault_probe = super::render0_lock_watchdog::fault_broker_wait();
    let mut broker = BROKER.lock();
    fault_probe.acquired();
    let mut result = PhysicalFaultServiceResult::default();
    service_physical_gpu_faults_locked(&mut broker, physical, &mut result);
    drop(broker);
    drop(fault_probe);
    finish_physical_gpu_fault_service(result);
}

/// Boot-owned GuC event/containment pump. It is deliberately independent of
/// Helio, Spirit, UI4, fonts, and every individual GPU consumer.
#[trueos_executor::task]
pub(crate) async fn gpu_fault_containment_task() {
    loop {
        service_physical_gpu_faults_once();
        Timer::after(Duration::from_millis(2)).await;
    }
}

/// Reset/device-loss hook for the physical driver. All tenant handles remain
/// queryable for diagnosis but reject further allocation and submission.
pub(crate) fn notify_physical_device_lost() -> u64 {
    let mut broker = BROKER.lock();
    let (epoch, newly_lost, clients) = mark_physical_device_lost_locked(&mut broker);
    drop(broker);
    for client in clients {
        crate::gpu::executor::notify_kernel_client_lost(client);
    }
    if newly_lost {
        crate::log_error!(
            target: "gpgpu";
            "vgpu: physical-device-lost=1 epoch={} reason=physical-driver-notification action=reject-all-devices-until-reset\n",
            epoch,
        );
    }
    epoch
}

fn mark_physical_device_lost_locked(broker: &mut Broker) -> (u64, bool, Vec<KernelClient>) {
    if broker.physical_lost {
        return (broker.epoch, false, Vec::new());
    }
    broker.physical_lost = true;
    broker.epoch = broker.epoch.wrapping_add(1).max(1);
    let epoch = broker.epoch;
    let mut clients = Vec::new();
    for slot in &mut broker.devices {
        let Some(device) = slot.record.as_mut() else {
            continue;
        };
        if let Some(client) = kernel_client_for_principal(device.principal)
            && !clients.contains(&client)
        {
            clients.push(client);
        }
        device.epoch = epoch;
        device.lost = true;
        for queue in &mut device.queues {
            let Some(queue) = queue.record.as_mut() else {
                continue;
            };
            if queue.timeline.completed < queue.timeline.submitted {
                queue.timeline.failures = queue.timeline.failures.saturating_add(1);
            }
        }
    }
    (epoch, true, clients)
}

/// Copy the broker's allocation counters without probing or validating the
/// physical GPU.
///
/// `mapped_bytes` is the broker's charged allocation size.  It describes bytes
/// mapped into mediated GPU address spaces, not physical dedicated-VRAM
/// residency.  The broker lock is held only while these counters are copied.
pub(crate) fn broker_memory_accounting() -> BrokerMemoryAccounting {
    let broker = BROKER.lock();
    let mut total_mapped_bytes = 0usize;
    let mut total_buffer_count = 0usize;
    let mut devices = Vec::new();

    for (slot, entry) in broker.devices.iter().enumerate() {
        let Some(device) = entry.record.as_ref() else {
            continue;
        };
        let buffer_count = device
            .buffers
            .iter()
            .filter(|slot| slot.record.is_some())
            .count();
        total_mapped_bytes = total_mapped_bytes.saturating_add(device.memory_used);
        total_buffer_count = total_buffer_count.saturating_add(buffer_count);
        devices.push(DeviceMemoryAccounting {
            handle: DeviceHandle(encode_handle(slot, entry.generation)),
            principal: device.principal,
            epoch: device.epoch,
            lost: device.lost,
            mapped_bytes: device.memory_used,
            memory_quota: device.quota.memory_bytes,
            buffer_count,
        });
    }

    BrokerMemoryAccounting {
        epoch: broker.epoch,
        total_mapped_bytes,
        total_buffer_count,
        devices,
    }
}

pub(crate) fn broker_status() -> BrokerStatus {
    let physical = physical_device();
    let info = physical.map(|device| device.adapter_info());
    let scheduler = physical
        .map(|device| device.scheduler_status())
        .unwrap_or_default();
    let broker = BROKER.lock();
    let kernel_context_boundaries = kernel_context_boundary_status(&broker);
    let mut devices = Vec::new();
    for (slot, entry) in broker.devices.iter().enumerate() {
        let Some(device) = entry.record.as_ref() else {
            continue;
        };
        let vm = match device.gpuvm {
            GpuVmBinding::Owned(vm) => Some(vm),
            GpuVmBinding::Borrowed { .. } => None,
        };
        let mut vvideo_buffers = 0usize;
        let mut vvideo_mapping_identity = true;
        let mut vvideo_mapping_digest = 0u64;
        for record in device
            .buffers
            .iter()
            .filter_map(|slot| slot.record.as_ref())
        {
            let BufferBacking::GuestPages { pages, .. } = &record.backing else {
                continue;
            };
            vvideo_buffers = vvideo_buffers.saturating_add(1);
            vvideo_mapping_digest ^= record
                .mapping_digest
                .rotate_left((vvideo_buffers & 63) as u32);
            vvideo_mapping_identity &= vm.is_some_and(|vm| {
                physical
                    .and_then(|gpu| gpu.verify_gpuvm_pages(vm, record.gpu, pages).ok())
                    .unwrap_or(false)
            });
        }
        devices.push(DeviceStatusSnapshot {
            handle: DeviceHandle(encode_handle(slot, entry.generation)),
            principal: device.principal,
            capabilities: device.capabilities,
            epoch: device.epoch,
            lost: device.lost,
            memory_used: device.memory_used,
            memory_quota: device.quota.memory_bytes,
            buffers: device
                .buffers
                .iter()
                .filter(|slot| slot.record.is_some())
                .count(),
            queues: device
                .queues
                .iter()
                .filter(|slot| slot.record.is_some())
                .count(),
            contexts: device.contexts.len(),
            kernel_context_capability: device.kernel_context_capability,
            vvideo_buffers,
            vvideo_mapping_identity,
            vvideo_mapping_digest,
            copied_upload_bytes: device.copied_upload_bytes,
            flushed_vvideo_bytes: device.flushed_vvideo_bytes,
        });
    }
    BrokerStatus {
        physical_ready: physical.is_some_and(|device| device.ready()),
        physical_name: info.map(|info| info.name).unwrap_or("none"),
        physical_device_id: info.map(|info| info.device_id).unwrap_or(0),
        physical_revision_id: info.map(|info| info.revision_id).unwrap_or(0),
        guc_submission: info.is_some_and(|info| info.guc_submission),
        epoch: broker.epoch,
        physical_lost: broker.physical_lost,
        scheduler,
        kernel_context_boundaries,
        devices,
    }
}

fn kernel_context_boundary_status(broker: &Broker) -> KernelContextBoundaryStatus {
    let mut report = KernelContextBoundaryStatus {
        coherent: true,
        unique_hwlrcas: true,
        unique_ppgtt_roots: true,
        ..KernelContextBoundaryStatus::default()
    };
    let mut identities: Vec<PhysicalContextDescriptor> = Vec::new();

    for device in broker
        .devices
        .iter()
        .filter_map(|slot| slot.record.as_ref())
    {
        let Some(identity) = device.kernel_context_capability else {
            report.coherent &= device.contexts.is_empty();
            continue;
        };
        report.bound = report.bound.saturating_add(1);
        if device.lost {
            report.lost_bound = report.lost_bound.saturating_add(1);
        } else {
            report.active = report.active.saturating_add(device.contexts.len());
        }
        let root_matches = matches!(
            device.gpuvm,
            GpuVmBinding::Borrowed { root_phys } if root_phys == identity.gpuvm_root_phys
        );
        let binding_matches = device.contexts.len() <= 1
            && device
                .contexts
                .iter()
                .all(|binding| binding.descriptor == identity);
        let live_context_present = !device.lost && device.contexts.len() == 1;
        report.coherent &= root_matches && binding_matches && live_context_present;

        for previous in &identities {
            report.unique_hwlrcas &=
                hwlrca_backing_identity(*previous) != hwlrca_backing_identity(identity);
            report.unique_ppgtt_roots &= previous.gpuvm_root_phys != identity.gpuvm_root_phys;
        }
        identities.push(identity);
    }
    let helio = live_kernel_context_descriptor(broker, Principal::KernelRender);
    let spirit = live_kernel_context_descriptor(broker, Principal::KernelGpgpuExecution);
    let font = live_kernel_context_descriptor(broker, Principal::KernelGpgpuFont);
    report.helio_render_live = helio.is_some();
    report.spirit_execution_live = spirit.is_some();
    report.font_engine_live = font.is_some();
    if let (Some(helio), Some(spirit)) = (helio, spirit) {
        report.helio_spirit_distinct_hwlrca =
            hwlrca_backing_identity(helio) != hwlrca_backing_identity(spirit);
        report.helio_spirit_distinct_ppgtt_root = helio.gpuvm_root_phys != 0
            && spirit.gpuvm_root_phys != 0
            && helio.gpuvm_root_phys != spirit.gpuvm_root_phys;
    }
    if let (Some(font), Some(helio)) = (font, helio) {
        report.font_helio_distinct_hwlrca =
            hwlrca_backing_identity(font) != hwlrca_backing_identity(helio);
        report.font_helio_distinct_ppgtt_root = font.gpuvm_root_phys != 0
            && helio.gpuvm_root_phys != 0
            && font.gpuvm_root_phys != helio.gpuvm_root_phys;
    }
    if let (Some(font), Some(spirit)) = (font, spirit) {
        report.font_spirit_distinct_hwlrca =
            hwlrca_backing_identity(font) != hwlrca_backing_identity(spirit);
        report.font_spirit_distinct_ppgtt_root = font.gpuvm_root_phys != 0
            && spirit.gpuvm_root_phys != 0
            && font.gpuvm_root_phys != spirit.gpuvm_root_phys;
    }
    report
}

fn live_kernel_context_descriptor(
    broker: &Broker,
    principal: Principal,
) -> Option<PhysicalContextDescriptor> {
    let mut matches = broker
        .devices
        .iter()
        .filter_map(|slot| slot.record.as_ref())
        .filter(|device| device.principal == principal);
    let device = matches.next()?;
    if matches.next().is_some() || device.lost || device.contexts.len() != 1 {
        return None;
    }
    let identity = device.kernel_context_capability?;
    let GpuVmBinding::Borrowed { root_phys } = device.gpuvm else {
        return None;
    };
    let binding = &device.contexts[0];
    (root_phys != 0 && root_phys == identity.gpuvm_root_phys && binding.descriptor == identity)
        .then_some(identity)
}

const fn hwlrca_backing_identity(descriptor: PhysicalContextDescriptor) -> (u32, u32) {
    (descriptor.hwlrca_hi, descriptor.hwlrca_lo & !0xFFF)
}

/// Guest heap and VM-slot storage may be reused only after every vGPU device
/// for this principal has been removed. A retained device may still name guest
/// physical pages even when the VM CPU has already stopped.
pub(crate) fn hull_guest_storage_reusable(vm_id: u8) -> bool {
    reconcile_shingle_completions();
    let bit = 1u64.checked_shl(vm_id as u32).unwrap_or(0);
    bit != 0 && hull_guest_reuse_fence_mask() & bit == 0
}

pub(crate) fn hull_guest_reuse_fence_mask() -> u64 {
    let mut mask = {
        let broker = BROKER.lock();
        broker
            .devices
            .iter()
            .filter_map(|slot| slot.record.as_ref())
            .filter_map(|device| match device.principal {
                Principal::HullGuest(vm_id) => Some(u32::from(vm_id)),
                _ => None,
            })
            .filter_map(|vm_id| 1u64.checked_shl(vm_id))
            .fold(0u64, |mask, bit| mask | bit)
    };
    for vm_id in 0..crate::allcaps::hv::VM_ID_LIMIT {
        if crate::allocators::hv_guest_dma_ranges_pinned(vm_id as u8) {
            mask |= 1u64.checked_shl(vm_id as u32).unwrap_or(0);
        }
    }
    mask
}

pub(crate) fn run_broker_self_test() -> BrokerSelfTestReport {
    let mut report = BrokerSelfTestReport::default();
    let a = Principal::RuntimeTest(0xA1);
    let b = Principal::RuntimeTest(0xB2);
    let requested = Capabilities::CLIENT_BASE;
    let Ok(dev_a) = open(a, requested) else {
        return report;
    };
    let Ok(dev_b) = open(b, requested) else {
        let _ = close(a, dev_a);
        return report;
    };
    report.opened = true;
    report.separate_gpuvms = device_gpuvm_root(a, dev_a)
        .zip(device_gpuvm_root(b, dev_b))
        .is_some_and(|(a_root, b_root)| a_root != 0 && b_root != 0 && a_root != b_root);

    if let Ok(buffer) =
        create_buffer(a, dev_a, PAGE_BYTES, BUFFER_USAGE_MAP_READ | BUFFER_USAGE_MAP_WRITE)
    {
        report.buffer_lifecycle = buffer_info(a, dev_a, buffer)
            .is_ok_and(|info| info.bytes == PAGE_BYTES)
            && write_buffer(a, dev_a, buffer, 7, b"vgpu").is_ok()
            && {
                let mut out = [0u8; 4];
                read_buffer(a, dev_a, buffer, 7, &mut out).is_ok() && out == *b"vgpu"
            };
        report.cross_principal_rejected =
            buffer_info(b, dev_a, buffer) == Err(VgpuError::PermissionDenied);
        let oversized = quota_for_device(a, requested)
            .memory_bytes
            .saturating_add(PAGE_BYTES);
        report.quota_rejected =
            create_buffer(a, dev_a, oversized, 0x1) == Err(VgpuError::QuotaExceeded);
        let _ = destroy_buffer(a, dev_a, buffer);
    }

    if let Ok(queue) = create_queue(a, dev_a, QueueClass::Compute) {
        let first = submit_control_nop(a, dev_a, queue);
        let second = submit_control_nop(a, dev_a, queue);
        report.timeline_monotonic = match (first, second) {
            (Ok(first), Ok(second)) => {
                first.value == 1
                    && second.value == 2
                    && wait_timeline(a, dev_a, queue, second.value).is_ok()
            }
            _ => false,
        };
        let _ = destroy_queue(a, dev_a, queue);
    }

    report.device_loss_propagated = mark_one_device_lost_for_test(a, dev_a)
        && create_queue(a, dev_a, QueueClass::Compute) == Err(VgpuError::DeviceLost)
        && device_info(a, dev_a).is_ok_and(|info| info.lost);

    let close_a = close(a, dev_a).is_ok();
    report.stale_handle_rejected = device_info(a, dev_a) == Err(VgpuError::InvalidHandle);
    let close_b = close(b, dev_b).is_ok();
    report.cleanup = close_a && close_b;
    report
}

fn mark_one_device_lost_for_test(principal: Principal, handle: DeviceHandle) -> bool {
    let mut broker = BROKER.lock();
    let epoch = broker.epoch.wrapping_add(1).max(1);
    broker.epoch = epoch;
    let Ok(device) = lookup_device_mut(&mut broker, handle, principal) else {
        return false;
    };
    device.epoch = epoch;
    device.lost = true;
    true
}

fn require_physical() -> Result<&'static dyn PhysicalGpuDevice, VgpuError> {
    if BROKER.lock().physical_lost {
        return Err(VgpuError::DeviceLost);
    }
    let physical = physical_device().ok_or(VgpuError::NoPhysicalDevice)?;
    if !physical.ready() {
        return Err(VgpuError::DeviceNotReady);
    }
    Ok(physical)
}

fn allowed_capabilities(
    principal: Principal,
    physical: &'static dyn PhysicalGpuDevice,
) -> Capabilities {
    let info = physical.adapter_info();
    let mut caps = Capabilities::CLIENT_BASE;
    if info.copy {
        caps = caps.union(Capabilities::COPY);
    }
    match principal {
        Principal::KernelRender
        | Principal::KernelRender1
        | Principal::KernelRender2
        | Principal::KernelGpgpuSystem
        | Principal::KernelGpgpuFont
        | Principal::KernelGpgpuExecution
        | Principal::KernelGpgpuEditLife
        | Principal::KernelGpgpuCodec
        | Principal::KernelLfm25
        | Principal::KernelUi4Compositor
        | Principal::KernelVcpy => caps
            .union(Capabilities::PRESENT)
            .union(Capabilities::KERNEL_CONTEXT),
        Principal::HullGuest(_) => caps.union(Capabilities::PRESENT),
        Principal::HostRuntime | Principal::RuntimeTest(_) => caps,
    }
}

const fn quota_for(principal: Principal) -> Quota {
    match principal {
        Principal::KernelRender
        | Principal::KernelRender1
        | Principal::KernelRender2
        | Principal::KernelGpgpuSystem
        | Principal::KernelGpgpuFont
        | Principal::KernelGpgpuExecution
        | Principal::KernelGpgpuEditLife
        | Principal::KernelGpgpuCodec
        | Principal::KernelLfm25
        | Principal::KernelUi4Compositor
        | Principal::KernelVcpy => Quota::KERNEL,
        Principal::HostRuntime => Quota::HOST,
        Principal::HullGuest(_) => Quota::GUEST,
        Principal::RuntimeTest(_) => Quota::TEST,
    }
}

const fn quota_for_device(principal: Principal, capabilities: Capabilities) -> Quota {
    if matches!(principal, Principal::HullGuest(_)) && capabilities.contains(Capabilities::PRESENT)
    {
        Quota::GUEST_PRESENT
    } else {
        quota_for(principal)
    }
}

const _: () = {
    assert!(Quota::GUEST.memory_bytes == 32 * 1024 * 1024);
    assert!(
        quota_for_device(Principal::HullGuest(0), Capabilities::CLIENT_BASE).memory_bytes
            == 32 * 1024 * 1024
    );
    assert!(
        quota_for_device(
            Principal::HullGuest(0),
            Capabilities::CLIENT_BASE.union(Capabilities::PRESENT),
        )
        .memory_bytes
            == 512 * 1024 * 1024
    );
    assert!(Quota::GUEST.buffers == 256);
};

fn ensure_kernel_device(
    broker: &mut Broker,
    client: KernelClient,
    root_phys: u64,
) -> Result<DeviceHandle, VgpuError> {
    if broker.physical_lost {
        return Err(VgpuError::DeviceLost);
    }
    let principal = client.principal();
    if let Some((handle, device)) = find_device_mut_by_principal(broker, principal) {
        let current_root = match device.gpuvm {
            GpuVmBinding::Owned(_) => return Err(VgpuError::InvalidHandle),
            GpuVmBinding::Borrowed { root_phys } => root_phys,
        };
        if current_root != root_phys {
            device.lost = true;
            return Err(VgpuError::DeviceLost);
        }
        return Ok(handle);
    }
    if root_phys == 0 {
        return Err(VgpuError::Physical(PhysicalGpuError::InvalidGpuVm));
    }
    let mut capabilities = Capabilities::CLIENT_BASE
        .union(Capabilities::PRESENT)
        .union(Capabilities::KERNEL_CONTEXT);
    if client == KernelClient::Vcpy {
        capabilities = capabilities.union(Capabilities::COPY);
    }
    let record = VirtualDevice {
        principal,
        capabilities,
        quota: Quota::KERNEL,
        epoch: broker.epoch,
        lost: false,
        gpuvm: GpuVmBinding::Borrowed { root_phys },
        kernel_context_capability: None,
        next_gpu_va: CLIENT_GPU_VA_BASE,
        memory_used: 0,
        copied_upload_bytes: 0,
        flushed_vvideo_bytes: 0,
        buffers: Vec::new(),
        surfaces: Vec::new(),
        shader_modules: Vec::new(),
        render_pipelines: Vec::new(),
        retained_meshes: Vec::new(),
        retained_textures: Vec::new(),
        drawable_depths: Vec::new(),
        prepared_raster_arena: None,
        indexed_stream: IndexedStream::default(),
        emomodel_skin: emomodel_skin::Slot::default(),
        voxy_stream_mesh: None,
        voxy_stream_source: None,
        voxy_stream_key: None,
        voxy_retained_streams: Vec::new(),
        voxy_stream_buffers: None,
        voxy_stream_in_flight: false,
        voxy_stream_owner: None,
        voxy_stream_quarantined: false,
        picasso_carrier: None,
        picasso_setup_in_flight: false,
        picasso_carrier_quarantined: false,
        pending_shingle_teardown: false,
        queues: Vec::new(),
        contexts: Vec::new(),
    };
    Ok(insert_device(broker, record))
}

fn ensure_kernel_queue(
    device: &mut VirtualDevice,
    class: QueueClass,
) -> Result<QueueHandle, VgpuError> {
    if let Some(handle) = find_queue_by_class(device, class) {
        return Ok(handle);
    }
    if device
        .queues
        .iter()
        .filter(|slot| slot.record.is_some())
        .count()
        >= device.quota.queues
    {
        return Err(VgpuError::QuotaExceeded);
    }
    Ok(insert_queue(
        device,
        QueueRecord {
            class,
            timeline: TimelineStatus::default(),
            failed_points: Vec::new(),
            in_flight: 0,
            shingle_pending: Vec::new(),
        },
    ))
}

fn point_status(
    queue: &QueueRecord,
    point: TimelinePoint,
) -> Result<TimelinePointStatus, VgpuError> {
    if point.value == 0 || point.value > queue.timeline.submitted {
        return Err(VgpuError::InvalidHandle);
    }
    if queue.failed_points.contains(&point.value) {
        return Ok(TimelinePointStatus::Failed);
    }
    if queue.timeline.completed >= point.value {
        Ok(TimelinePointStatus::Complete)
    } else {
        Ok(TimelinePointStatus::Pending)
    }
}

fn device_gpuvm_root(principal: Principal, handle: DeviceHandle) -> Option<u64> {
    let physical = physical_device()?;
    let broker = BROKER.lock();
    let device = lookup_device(&broker, handle, principal).ok()?;
    match device.gpuvm {
        GpuVmBinding::Owned(vm) => physical.gpuvm_root_phys(vm).ok(),
        GpuVmBinding::Borrowed { root_phys } => Some(root_phys),
    }
}

fn destroy_device_contexts_locked(
    broker: &mut Broker,
    physical: &'static dyn PhysicalGpuDevice,
    handle: DeviceHandle,
    principal: Principal,
    fault_service: &mut PhysicalFaultServiceResult,
) -> Result<usize, VgpuError> {
    let mut destroyed = 0usize;
    loop {
        if broker.physical_lost {
            return Err(VgpuError::DeviceLost);
        }
        let Some(context) = lookup_device(broker, handle, principal)?
            .contexts
            .last()
            .map(|binding| binding.context)
        else {
            return Ok(destroyed);
        };

        let exact_before = fault_service.exact_reports.len();
        let result = physical.destroy_context(context);
        // Keep the binding visible until every G2H event consumed by DESTROY
        // has been classified. Removing it first would turn an exact owner into
        // a false global ownership failure.
        service_physical_gpu_faults_locked(broker, physical, fault_service);
        let boundary_faulted = broker.physical_lost
            || fault_service.exact_reports[exact_before..]
                .iter()
                .any(|fault| fault.context == context);
        if boundary_faulted {
            return Err(VgpuError::DeviceLost);
        }
        result?;

        let device = lookup_device_mut(broker, handle, principal)?;
        let Some(binding) = device.contexts.last() else {
            return Err(VgpuError::InvalidHandle);
        };
        if binding.context != context {
            device.lost = true;
            return Err(VgpuError::DeviceLost);
        }
        device.contexts.pop();
        destroyed = destroyed.saturating_add(1);
    }
}

fn destroy_device_resources(
    physical: &'static dyn PhysicalGpuDevice,
    device: &mut VirtualDevice,
) -> Result<(), VgpuError> {
    // An ambiguous carrier execution is boot-lifetime quarantine.  Check it
    // before taking any resident allocation or carrier token: RCS0 may still
    // own those pages, so teardown must not guess at release.
    if device.picasso_carrier_quarantined
        || device.voxy_stream_quarantined
        || device.indexed_stream.quarantined
        || device.emomodel_skin.quarantined()
    {
        return Err(VgpuError::DeviceLost);
    }
    if device_has_operation_leases(device) {
        return Err(VgpuError::Busy);
    }
    if !device.contexts.is_empty() {
        // Physical context teardown must run through
        // `destroy_device_contexts_locked` while the broker mapping is visible.
        return Err(VgpuError::DeviceLost);
    }
    let vm = match device.gpuvm {
        GpuVmBinding::Owned(vm) => Some(vm),
        GpuVmBinding::Borrowed { .. } => None,
    };
    if device.surfaces.iter().any(|slot| slot.record.is_some()) {
        return Err(VgpuError::Busy);
    }
    if let Some(skin) = device.indexed_stream.live_skin.take() {
        let charge = skin.charge;
        if !skin.release() {
            device.indexed_stream.quarantined = true;
            device.lost = true;
            return Err(VgpuError::DeviceLost);
        }
        device.memory_used -= charge;
    }
    if let Some(mesh) = device.indexed_stream.mesh.as_ref() {
        if Arc::strong_count(mesh) != 1 {
            return Err(VgpuError::Busy);
        }
        if !crate::intel::render::release_resident_triangle_mesh(mesh) {
            device.indexed_stream.quarantined = true;
            device.lost = true;
            return Err(VgpuError::DeviceLost);
        }
        device.memory_used -= mesh.storage_bytes;
        device.indexed_stream.mesh = None;
    }
    if let Some(mesh) = device.voxy_stream_mesh.as_ref() {
        if Arc::strong_count(mesh) != 1 {
            return Err(VgpuError::Busy);
        }
        if !crate::intel::render::release_resident_triangle_mesh(mesh) {
            device.voxy_stream_quarantined = true;
            device.lost = true;
            return Err(VgpuError::DeviceLost);
        }
        device.memory_used = device.memory_used.saturating_sub(mesh.storage_bytes);
        device.voxy_stream_mesh = None;
    }
    while let Some(entry) = device.voxy_retained_streams.last() {
        if Arc::strong_count(&entry.mesh) != 1 {
            return Err(VgpuError::Busy);
        }
        if !crate::intel::render::release_resident_triangle_mesh(&entry.mesh) {
            device.voxy_stream_quarantined = true;
            device.lost = true;
            return Err(VgpuError::DeviceLost);
        }
        device.memory_used = device.memory_used.saturating_sub(entry.mesh.storage_bytes);
        device.voxy_retained_streams.pop();
    }
    for slot in &mut device.retained_textures {
        if let Some(record) = slot.record.take() {
            let resident = Arc::try_unwrap(record.resident).map_err(|_| VgpuError::Busy)?;
            if !crate::intel::render::release_resident_sampled_texture(&resident) {
                device.picasso_carrier_quarantined = true;
                device.lost = true;
                return Err(VgpuError::DeviceLost);
            }
        }
    }
    device.retained_textures.clear();
    for (_, depth) in &device.drawable_depths {
        if Arc::strong_count(depth) != 1 {
            return Err(VgpuError::Busy);
        }
    }
    while let Some((_, depth)) = device.drawable_depths.last() {
        if !crate::intel::render::release_drawable_depth(depth) {
            device.picasso_carrier_quarantined = true;
            device.lost = true;
            return Err(VgpuError::DeviceLost);
        }
        device.drawable_depths.pop();
    }
    if let Some(arena) = device.prepared_raster_arena.take() {
        if !crate::intel::render::release_fixed_gl_arena(&arena) {
            core::mem::forget(arena);
            device.picasso_carrier_quarantined = true;
            device.lost = true;
            return Err(VgpuError::DeviceLost);
        }
        device.memory_used = device.memory_used.saturating_sub(arena.bytes());
    }

    for slot in &mut device.retained_meshes {
        if let Some(record) = slot.record.take() {
            if let Some(static_geometry) = record.static_geometry {
                let meshes =
                    Arc::try_unwrap(static_geometry.meshes).map_err(|_| VgpuError::Busy)?;
                for mesh in &meshes {
                    if !crate::intel::render::release_resident_triangle_mesh(mesh) {
                        // The carrier unmap may be ambiguous.  Preserve the
                        // exact lease for reattachment and never proceed to
                        // another resident release or GPUVM destruction.
                        device.picasso_carrier_quarantined = true;
                        device.lost = true;
                        return Err(VgpuError::DeviceLost);
                    }
                }
            }
            let resident = Arc::try_unwrap(record.resident).map_err(|_| VgpuError::Busy)?;
            if !crate::intel::render::release_resident_churn_forward(&resident) {
                device.picasso_carrier_quarantined = true;
                device.lost = true;
                return Err(VgpuError::DeviceLost);
            }
        }
    }
    device.retained_meshes.clear();
    if let Some(carrier) = device.picasso_carrier {
        if !crate::intel::render::teardown_picasso_render1(carrier, physical) {
            // Do not `take()` before success: teardown may have failed while
            // detached, where the carrier's broker quarantine callback has
            // no record to update.  The local device is what gets reattached.
            device.picasso_carrier_quarantined = true;
            device.lost = true;
            return Err(VgpuError::DeviceLost);
        }
        device.picasso_carrier = None;
    }
    device.render_pipelines.clear();
    device.shader_modules.clear();
    for slot in &mut device.buffers {
        if let Some(record) = slot.record.as_mut() {
            if let Some(atlas) = record.indexed_atlas.as_ref() {
                if Arc::strong_count(atlas) != 1 {
                    return Err(VgpuError::Busy);
                }
                if !crate::intel::render::release_resident_sampled_texture(atlas) {
                    device.indexed_stream.quarantined = true;
                    device.lost = true;
                    return Err(VgpuError::DeviceLost);
                }
                record.indexed_atlas = None;
            }
            release_sampled_buffer(record)?;
        }
        if let Some(record) = slot.record.as_ref() {
            let vm = vm.ok_or(VgpuError::Unsupported)?;
            physical.unmap_gpuvm(vm, record.gpu, record.bytes)?;
        }
        if let Some(mut record) = slot.record.take() {
            if let Some(import) = record.render_import.take()
                && !crate::intel::render::release_resident_render_buffer(&import)
            {
                return Err(VgpuError::DeviceLost);
            }
            release_buffer_backing(&mut record);
        }
    }
    device.memory_used = 0;
    if let Some(vm) = vm {
        physical.destroy_gpuvm(vm)?;
    }
    Ok(())
}

fn device_has_pending_shingle_leases(device: &VirtualDevice) -> bool {
    device
        .queues
        .iter()
        .filter_map(|slot| slot.record.as_ref())
        .any(|queue| !queue.shingle_pending.is_empty())
        || device
            .buffers
            .iter()
            .filter_map(|slot| slot.record.as_ref())
            .any(|record| {
                record.shingle_gen_timeline.iter().any(|&t| t != 0)
                    || record.shingle_atlas_timeline != 0
            })
}

fn device_has_only_pending_shingle_leases(device: &VirtualDevice) -> bool {
    let has_shingle = device_has_pending_shingle_leases(device);
    if !has_shingle {
        return false;
    }
    let other_busy = device.emomodel_skin.busy()
        || device.picasso_setup_in_flight
        || device.voxy_stream_in_flight
        || device.indexed_stream.lease.is_some()
        || device
            .buffers
            .iter()
            .filter_map(|slot| slot.record.as_ref())
            .any(|record| record.in_flight != 0)
        || device
            .surfaces
            .iter()
            .filter_map(|slot| slot.record.as_ref())
            .any(|record| record.in_flight != 2 || record.shingle_retire_timeline == 0)
        || device
            .queues
            .iter()
            .filter_map(|slot| slot.record.as_ref())
            .any(|record| record.in_flight != 0)
        || device
            .retained_meshes
            .iter()
            .filter_map(|slot| slot.record.as_ref())
            .any(|record| record.in_flight != 0)
        || device
            .retained_textures
            .iter()
            .filter_map(|slot| slot.record.as_ref())
            .any(|record| {
                record.writing || record.in_flight != 0 || Arc::strong_count(&record.resident) != 1
            });
    !other_busy
}

fn device_has_operation_leases(device: &VirtualDevice) -> bool {
    device_has_pending_shingle_leases(device)
        || device.emomodel_skin.busy()
        || device.picasso_setup_in_flight
        || device.voxy_stream_in_flight
        || device.indexed_stream.lease.is_some()
        || device
            .buffers
            .iter()
            .filter_map(|slot| slot.record.as_ref())
            .any(|record| record.in_flight != 0)
        || device
            .surfaces
            .iter()
            .filter_map(|slot| slot.record.as_ref())
            .any(|record| record.in_flight != 0)
        || device
            .queues
            .iter()
            .filter_map(|slot| slot.record.as_ref())
            .any(|record| record.in_flight != 0)
        || device
            .retained_meshes
            .iter()
            .filter_map(|slot| slot.record.as_ref())
            .any(|record| record.in_flight != 0)
        || device
            .retained_textures
            .iter()
            .filter_map(|slot| slot.record.as_ref())
            .any(|record| {
                record.writing || record.in_flight != 0 || Arc::strong_count(&record.resident) != 1
            })
}

fn update_streaming_sampled_buffer(
    cache: &SampledBufferCache,
    offset: usize,
    bytes: &[u8],
) -> Result<(), VgpuError> {
    if !cache.streaming {
        return Err(VgpuError::Unsupported);
    }
    if Arc::strong_count(&cache.resident) != 1 {
        return Err(VgpuError::Busy);
    }
    let end = offset
        .checked_add(bytes.len())
        .ok_or(VgpuError::Unsupported)?;
    if end > cache.bytes || !cache.resident.storage.write_and_flush(offset, bytes) {
        return Err(VgpuError::Unsupported);
    }
    Ok(())
}

fn release_sampled_buffer(record: &mut BufferRecord) -> Result<usize, VgpuError> {
    let Some(cache) = record.sampled.as_ref() else {
        return Ok(0);
    };
    if Arc::strong_count(&cache.resident) != 1 {
        return Err(VgpuError::Busy);
    }
    if !crate::intel::render::release_resident_sampled_texture(&cache.resident) {
        return Err(VgpuError::DeviceLost);
    }
    let bytes = cache.bytes;
    record.sampled = None;
    Ok(bytes)
}

fn release_buffer_backing(record: &mut BufferRecord) {
    match &mut record.backing {
        BufferBacking::Dma { virt, .. } => crate::dma::dealloc(*virt, record.bytes),
        BufferBacking::GuestPages { dma_pin, .. } => {
            if let Some(pin) = dma_pin.take() {
                // Every caller reaches this helper only after a successful
                // physical unmap. If token validation unexpectedly fails, the
                // allocator's aggregate pin count remains sticky/fail-closed.
                let _ = crate::allocators::release_hv_guest_dma_pin(pin);
            }
        }
    }
}

fn insert_device(broker: &mut Broker, record: VirtualDevice) -> DeviceHandle {
    if let Some((slot, entry)) = broker
        .devices
        .iter_mut()
        .enumerate()
        .find(|(_, entry)| entry.record.is_none())
    {
        entry.generation = entry.generation.wrapping_add(1).max(1);
        entry.record = Some(record);
        return DeviceHandle(encode_handle(slot, entry.generation));
    }
    broker.devices.push(DeviceSlot {
        generation: 1,
        record: Some(record),
    });
    DeviceHandle(encode_handle(broker.devices.len() - 1, 1))
}

fn insert_buffer(device: &mut VirtualDevice, record: BufferRecord) -> BufferHandle {
    if let Some((slot, entry)) = device
        .buffers
        .iter_mut()
        .enumerate()
        .find(|(_, entry)| entry.record.is_none())
    {
        entry.generation = entry.generation.wrapping_add(1).max(1);
        entry.record = Some(record);
        return BufferHandle(encode_handle(slot, entry.generation));
    }
    device.buffers.push(BufferSlot {
        generation: 1,
        record: Some(record),
    });
    BufferHandle(encode_handle(device.buffers.len() - 1, 1))
}

fn insert_surface(device: &mut VirtualDevice, record: SurfaceRecord) -> SurfaceHandle {
    if let Some((slot, entry)) = device
        .surfaces
        .iter_mut()
        .enumerate()
        .find(|(_, entry)| entry.record.is_none())
    {
        entry.generation = entry.generation.wrapping_add(1).max(1);
        entry.record = Some(record);
        return SurfaceHandle(encode_handle(slot, entry.generation));
    }
    device.surfaces.push(SurfaceSlot {
        generation: 1,
        record: Some(record),
    });
    SurfaceHandle(encode_handle(device.surfaces.len() - 1, 1))
}

fn insert_shader_module(
    device: &mut VirtualDevice,
    record: ShaderModuleRecord,
) -> ShaderModuleHandle {
    if let Some((slot, entry)) = device
        .shader_modules
        .iter_mut()
        .enumerate()
        .find(|(_, entry)| entry.record.is_none())
    {
        entry.generation = entry.generation.wrapping_add(1).max(1);
        entry.record = Some(record);
        return ShaderModuleHandle(encode_handle(slot, entry.generation));
    }
    device.shader_modules.push(ShaderModuleSlot {
        generation: 1,
        record: Some(record),
    });
    ShaderModuleHandle(encode_handle(device.shader_modules.len() - 1, 1))
}

fn insert_render_pipeline(
    device: &mut VirtualDevice,
    record: RenderPipelineRecord,
) -> RenderPipelineHandle {
    if let Some((slot, entry)) = device
        .render_pipelines
        .iter_mut()
        .enumerate()
        .find(|(_, entry)| entry.record.is_none())
    {
        entry.generation = entry.generation.wrapping_add(1).max(1);
        entry.record = Some(record);
        return RenderPipelineHandle(encode_handle(slot, entry.generation));
    }
    device.render_pipelines.push(RenderPipelineSlot {
        generation: 1,
        record: Some(record),
    });
    RenderPipelineHandle(encode_handle(device.render_pipelines.len() - 1, 1))
}

fn insert_retained_mesh(
    device: &mut VirtualDevice,
    record: RetainedMeshRecord,
) -> RetainedMeshHandle {
    if let Some((slot, entry)) = device
        .retained_meshes
        .iter_mut()
        .enumerate()
        .find(|(_, entry)| entry.record.is_none())
    {
        entry.generation = entry.generation.wrapping_add(1).max(1);
        entry.record = Some(record);
        return RetainedMeshHandle(encode_handle(slot, entry.generation));
    }
    device.retained_meshes.push(RetainedMeshSlot {
        generation: 1,
        record: Some(record),
    });
    RetainedMeshHandle(encode_handle(device.retained_meshes.len() - 1, 1))
}

fn insert_retained_texture(
    device: &mut VirtualDevice,
    record: RetainedTextureRecord,
) -> RetainedTextureHandle {
    if let Some((slot, entry)) = device
        .retained_textures
        .iter_mut()
        .enumerate()
        .find(|(_, entry)| entry.record.is_none())
    {
        entry.generation = entry.generation.wrapping_add(1).max(1);
        entry.record = Some(record);
        return RetainedTextureHandle(encode_handle(slot, entry.generation));
    }
    device.retained_textures.push(RetainedTextureSlot {
        generation: 1,
        record: Some(record),
    });
    RetainedTextureHandle(encode_handle(device.retained_textures.len() - 1, 1))
}

fn insert_queue(device: &mut VirtualDevice, record: QueueRecord) -> QueueHandle {
    if let Some((slot, entry)) = device
        .queues
        .iter_mut()
        .enumerate()
        .find(|(_, entry)| entry.record.is_none())
    {
        entry.generation = entry.generation.wrapping_add(1).max(1);
        entry.record = Some(record);
        return QueueHandle(encode_handle(slot, entry.generation));
    }
    device.queues.push(QueueSlot {
        generation: 1,
        record: Some(record),
    });
    QueueHandle(encode_handle(device.queues.len() - 1, 1))
}

fn lookup_device<'a>(
    broker: &'a Broker,
    handle: DeviceHandle,
    principal: Principal,
) -> Result<&'a VirtualDevice, VgpuError> {
    let (slot, generation) = decode_handle(handle.raw())?;
    let entry = broker.devices.get(slot).ok_or(VgpuError::InvalidHandle)?;
    if entry.generation != generation {
        return Err(VgpuError::InvalidHandle);
    }
    let device = entry.record.as_ref().ok_or(VgpuError::InvalidHandle)?;
    if device.pending_shingle_teardown {
        return Err(VgpuError::InvalidHandle);
    }
    if device.principal != principal {
        return Err(VgpuError::PermissionDenied);
    }
    Ok(device)
}

fn lookup_device_mut<'a>(
    broker: &'a mut Broker,
    handle: DeviceHandle,
    principal: Principal,
) -> Result<&'a mut VirtualDevice, VgpuError> {
    let (slot, generation) = decode_handle(handle.raw())?;
    let entry = broker
        .devices
        .get_mut(slot)
        .ok_or(VgpuError::InvalidHandle)?;
    if entry.generation != generation {
        return Err(VgpuError::InvalidHandle);
    }
    let device = entry.record.as_mut().ok_or(VgpuError::InvalidHandle)?;
    if device.pending_shingle_teardown {
        return Err(VgpuError::InvalidHandle);
    }
    if device.principal != principal {
        return Err(VgpuError::PermissionDenied);
    }
    Ok(device)
}

fn find_device_by_principal(
    broker: &Broker,
    principal: Principal,
) -> Option<(DeviceHandle, &VirtualDevice)> {
    broker.devices.iter().enumerate().find_map(|(slot, entry)| {
        let device = entry.record.as_ref()?;
        (device.principal == principal)
            .then_some((DeviceHandle(encode_handle(slot, entry.generation)), device))
    })
}

fn find_device_mut_by_principal(
    broker: &mut Broker,
    principal: Principal,
) -> Option<(DeviceHandle, &mut VirtualDevice)> {
    broker
        .devices
        .iter_mut()
        .enumerate()
        .find_map(|(slot, entry)| {
            let device = entry.record.as_mut()?;
            (device.principal == principal)
                .then_some((DeviceHandle(encode_handle(slot, entry.generation)), device))
        })
}

fn lookup_buffer(device: &VirtualDevice, handle: BufferHandle) -> Result<&BufferRecord, VgpuError> {
    let (slot, generation) = decode_handle(handle.raw())?;
    let entry = device.buffers.get(slot).ok_or(VgpuError::InvalidHandle)?;
    if entry.generation != generation {
        return Err(VgpuError::InvalidHandle);
    }
    entry.record.as_ref().ok_or(VgpuError::InvalidHandle)
}


fn lookup_buffer_mut(
    device: &mut VirtualDevice,
    handle: BufferHandle,
) -> Result<&mut BufferRecord, VgpuError> {
    let (slot, generation) = decode_handle(handle.raw())?;
    let entry = device
        .buffers
        .get_mut(slot)
        .ok_or(VgpuError::InvalidHandle)?;
    if entry.generation != generation {
        return Err(VgpuError::InvalidHandle);
    }
    entry.record.as_mut().ok_or(VgpuError::InvalidHandle)
}

fn lookup_surface_mut(
    device: &mut VirtualDevice,
    handle: SurfaceHandle,
) -> Result<&mut SurfaceRecord, VgpuError> {
    let (slot, generation) = decode_handle(handle.raw())?;
    let entry = device
        .surfaces
        .get_mut(slot)
        .ok_or(VgpuError::InvalidHandle)?;
    if entry.generation != generation {
        return Err(VgpuError::InvalidHandle);
    }
    entry.record.as_mut().ok_or(VgpuError::InvalidHandle)
}

fn lookup_shader_module(
    device: &VirtualDevice,
    handle: ShaderModuleHandle,
) -> Result<&ShaderModuleRecord, VgpuError> {
    let (slot, generation) = decode_handle(handle.raw())?;
    let entry = device
        .shader_modules
        .get(slot)
        .ok_or(VgpuError::InvalidHandle)?;
    if entry.generation != generation {
        return Err(VgpuError::InvalidHandle);
    }
    entry.record.as_ref().ok_or(VgpuError::InvalidHandle)
}

fn lookup_render_pipeline(
    device: &VirtualDevice,
    handle: RenderPipelineHandle,
) -> Result<&RenderPipelineRecord, VgpuError> {
    let (slot, generation) = decode_handle(handle.raw())?;
    let entry = device
        .render_pipelines
        .get(slot)
        .ok_or(VgpuError::InvalidHandle)?;
    if entry.generation != generation {
        return Err(VgpuError::InvalidHandle);
    }
    entry.record.as_ref().ok_or(VgpuError::InvalidHandle)
}

fn lookup_retained_mesh(
    device: &VirtualDevice,
    handle: RetainedMeshHandle,
) -> Result<&RetainedMeshRecord, VgpuError> {
    let (slot, generation) = decode_handle(handle.raw())?;
    let entry = device
        .retained_meshes
        .get(slot)
        .ok_or(VgpuError::InvalidHandle)?;
    if entry.generation != generation {
        return Err(VgpuError::InvalidHandle);
    }
    entry.record.as_ref().ok_or(VgpuError::InvalidHandle)
}

fn lookup_retained_mesh_mut(
    device: &mut VirtualDevice,
    handle: RetainedMeshHandle,
) -> Result<&mut RetainedMeshRecord, VgpuError> {
    let (slot, generation) = decode_handle(handle.raw())?;
    let entry = device
        .retained_meshes
        .get_mut(slot)
        .ok_or(VgpuError::InvalidHandle)?;
    if entry.generation != generation {
        return Err(VgpuError::InvalidHandle);
    }
    entry.record.as_mut().ok_or(VgpuError::InvalidHandle)
}

fn lookup_retained_texture(
    device: &VirtualDevice,
    handle: RetainedTextureHandle,
) -> Result<&RetainedTextureRecord, VgpuError> {
    let (slot, generation) = decode_handle(handle.raw())?;
    let entry = device
        .retained_textures
        .get(slot)
        .ok_or(VgpuError::InvalidHandle)?;
    if entry.generation != generation {
        return Err(VgpuError::InvalidHandle);
    }
    entry.record.as_ref().ok_or(VgpuError::InvalidHandle)
}

fn lookup_queue(device: &VirtualDevice, handle: QueueHandle) -> Result<&QueueRecord, VgpuError> {
    let (slot, generation) = decode_handle(handle.raw())?;
    let entry = device.queues.get(slot).ok_or(VgpuError::InvalidHandle)?;
    if entry.generation != generation {
        return Err(VgpuError::InvalidHandle);
    }
    entry.record.as_ref().ok_or(VgpuError::InvalidHandle)
}

fn lookup_queue_mut(
    device: &mut VirtualDevice,
    handle: QueueHandle,
) -> Result<&mut QueueRecord, VgpuError> {
    let (slot, generation) = decode_handle(handle.raw())?;
    let entry = device
        .queues
        .get_mut(slot)
        .ok_or(VgpuError::InvalidHandle)?;
    if entry.generation != generation {
        return Err(VgpuError::InvalidHandle);
    }
    entry.record.as_mut().ok_or(VgpuError::InvalidHandle)
}

fn find_queue_by_class(device: &VirtualDevice, class: QueueClass) -> Option<QueueHandle> {
    device.queues.iter().enumerate().find_map(|(slot, entry)| {
        let queue = entry.record.as_ref()?;
        (queue.class == class).then_some(QueueHandle(encode_handle(slot, entry.generation)))
    })
}

fn ensure_live(device: &VirtualDevice) -> Result<(), VgpuError> {
    if device.lost {
        Err(VgpuError::DeviceLost)
    } else {
        Ok(())
    }
}

const fn encode_handle(slot: usize, generation: u32) -> u64 {
    ((generation as u64) << 32) | slot as u64 + 1
}

const fn decode_handle(raw: u64) -> Result<(usize, u32), VgpuError> {
    let one_based = raw as u32;
    if one_based == 0 {
        return Err(VgpuError::InvalidHandle);
    }
    Ok(((one_based - 1) as usize, (raw >> 32) as u32))
}

fn align_up(value: usize, align: usize) -> Option<usize> {
    value
        .checked_add(align - 1)
        .map(|value| value & !(align - 1))
}

fn align_up_u64(value: u64, align: u64) -> Option<u64> {
    value
        .checked_add(align - 1)
        .map(|value| value & !(align - 1))
}

fn ranges_overlap(a_start: u64, a_bytes: usize, b_start: u64, b_bytes: usize) -> bool {
    let a_end = a_start.saturating_add(a_bytes as u64);
    let b_end = b_start.saturating_add(b_bytes as u64);
    a_start < b_end && b_start < a_end
}

fn vvideo_mapping_digest(epoch: u64, guest_va: u64, gpu: u64, pages: usize) -> u64 {
    // A non-cryptographic identifier for the opaque mapping configuration.
    // Exact PPGTT/HPA identity is reported separately after a page-by-page
    // broker verification; never mix an HPA into a guest-visible digest.
    let mut digest = 0xCBF2_9CE4_8422_2325u64 ^ epoch;
    digest = (digest ^ guest_va).wrapping_mul(0x0000_0100_0000_01B3);
    digest = (digest ^ gpu).wrapping_mul(0x0000_0100_0000_01B3);
    (digest ^ pages as u64).wrapping_mul(0x0000_0100_0000_01B3)
}

/// A GPU producer pins the mapping and excludes new render readers until its
/// completion marker retires. Never drop this lease after an unproven GPU failure.
pub(crate) struct RetainedTextureWrite {
    principal: Principal,
    device: DeviceHandle,
    texture: RetainedTextureHandle,
    resident: Arc<crate::intel::render::ResidentSampledTexture>,
}
impl RetainedTextureWrite {
    pub(crate) fn surface(&self) -> crate::intel::gpgpu::GpgpuRgba8Surface {
        let t = &self.resident;
        crate::intel::gpgpu::GpgpuRgba8Surface::new(
            t.storage.storage_phys(),
            t.storage.gpu_base(),
            t.storage.storage_bytes(),
            t.width,
            t.height,
            t.pitch,
        )
        .expect("validated resident texture")
    }
}
impl Drop for RetainedTextureWrite {
    fn drop(&mut self) {
        let mut broker = BROKER.lock();
        if let Ok(device) = lookup_device_mut(&mut broker, self.device, self.principal) {
            if let Ok((slot, generation)) = decode_handle(self.texture.raw()) {
                if let Some(entry) = device.retained_textures.get_mut(slot) {
                    if entry.generation == generation {
                        if let Some(record) = &mut entry.record {
                            record.writing = false;
                        }
                    }
                }
            }
        }
    }
}
pub(crate) fn acquire_retained_texture_write(
    principal: Principal,
    device_handle: DeviceHandle,
    texture: RetainedTextureHandle,
) -> Result<RetainedTextureWrite, VgpuError> {
    let mut broker = BROKER.lock();
    let device = lookup_device_mut(&mut broker, device_handle, principal)?;
    ensure_live(device)?;
    let (slot, generation) = decode_handle(texture.raw())?;
    let entry = device
        .retained_textures
        .get_mut(slot)
        .ok_or(VgpuError::InvalidHandle)?;
    if entry.generation != generation {
        return Err(VgpuError::InvalidHandle);
    }
    let record = entry.record.as_mut().ok_or(VgpuError::InvalidHandle)?;
    if record.epoch != device.epoch
        || device.picasso_carrier != Some(record.carrier)
        || device.picasso_carrier_quarantined
    {
        return Err(VgpuError::DeviceLost);
    }
    if record.writing || record.in_flight != 0 || Arc::strong_count(&record.resident) != 1 {
        return Err(VgpuError::Busy);
    }
    record.writing = true;
    Ok(RetainedTextureWrite {
        principal,
        device: device_handle,
        texture,
        resident: Arc::clone(&record.resident),
    })
}
