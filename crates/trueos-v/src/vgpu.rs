//! Opaque TRUEOS virtual GPU control facade.
//!
//! This is deliberately below WebGPU/OpenCL: it exposes tenant devices,
//! buffers, queues and timelines, but no Intel MMIO, physical addresses,
//! page-table entries, GuC context IDs, or shader-language semantics.

extern crate alloc;

use alloc::alloc::{Layout, alloc_zeroed, dealloc};
use core::ptr::NonNull;

use crate::vcabi;

unsafe extern "C" {
    fn trueos_vlayer_vram_snapshot_read(offset: usize, out_ptr: *mut u8, out_cap: usize) -> isize;
}

pub const ERR_IO: i32 = -5;
pub const ERR_BAD_HANDLE: i32 = -9;
pub const ERR_OUT_OF_MEMORY: i32 = -12;
pub const ERR_PERMISSION: i32 = -13;
pub const ERR_BUSY: i32 = -16;
pub const ERR_NO_DEVICE: i32 = -19;
pub const ERR_DEVICE_LOST: i32 = -32;
pub const ERR_UNSUPPORTED: i32 = -95;
pub const BUFFER_USAGE_MAP_READ: u32 = 1 << 0;
pub const BUFFER_USAGE_MAP_WRITE: u32 = 1 << 1;
pub const BUFFER_USAGE_STORAGE: u32 = 1 << 2;
pub const BUFFER_USAGE_COPY_SRC: u32 = 1 << 3;
pub const BUFFER_USAGE_COPY_DST: u32 = 1 << 4;
pub const BUFFER_USAGE_VERTEX: u32 = 1 << 5;
pub const BUFFER_USAGE_INDEX: u32 = 1 << 6;
pub const BUFFER_INFO_FLAG_VVIDEO_MEM: u32 = 1 << 0;
/// Stable UI4 lease/storage token, not a selectable WebGPU texture format.
/// Native graphics leases currently expose RGBA8 UNORM pixels. The historical
/// constant name is retained for packed-application ABI compatibility.
pub const SURFACE_FORMAT_RGBA8_UNORM_SRGB: u32 = 1;
pub const SURFACE_FORMAT_UI4_DEFAULT: u32 = SURFACE_FORMAT_RGBA8_UNORM_SRGB;
/// Authenticated AOT package backing the first WGPU graphics-module contract.
/// The value is the stable FNV-1a digest of the exact WGSL accepted by the
/// Picasso renderer adapter, not an application/demo selector.
pub const SHADER_PACKAGE_CLIP_POSITION3_RGBA_FNV1A64: u64 = 0x1438_5963_136A_A36F;
/// Authenticated position-only package whose fragment color is supplied as
/// one `vec4<f32>` block of WGPU immediate data for each indexed draw.
pub const SHADER_PACKAGE_CLIP_POSITION3_IMMEDIATE_RGBA_FNV1A64: u64 = 0x4A7C_D238_6AA5_C232;
/// Exact headless WGSL package; native ISA targets physical Intel 8086:9A49
/// rev01 and 8086:4680 rev0C, compiled separately to identical code and state.
/// Vertex buffer prefix: 80 camera bytes, then 32-byte float4 position/color vertices.
pub const SHADER_PACKAGE_VOXY_HEADLESS_FNV1A64: u64 = 0x2EAA72CFCA1B1C77;
/// World-camera Voxygen vertices whose second float4 carries sampled atlas UV.
/// Native VS is unchanged; the sampled fragment stage consumes location0.xy.
pub const SHADER_PACKAGE_VOXY_HEADLESS_TEXTURE_FNV1A64: u64 = 0xF84DE655632EF102;
/// Original Voxy bring-up figure pair, independently compiled for Intel 8086:4680 rev0C and 8086:9A49 rev01.
/// Shader module admission is separate from the figure draw submission contract.
pub const SHADER_PACKAGE_VOXY_FIGURE_FNV1A64: u64 = 0x7FC293E6AD8FF894;
/// Prefix in figure vertex uploads: Globals(512), Locals(144 + 16 padding), Bones(2048).
/// Flat cloud plane, packed exact weather/frame values and original noise. ADL-S only.
pub const SHADER_PACKAGE_VOXY_FLAT_CLOUD_FNV1A64: u64 = 0x07442C9AD2E3AAF8;
pub const VOXY_FIGURE_STATE_BYTES: usize = 2720;
pub const VOXY_HEADLESS_CAMERA_BYTES: usize = 80;
pub const VOXY_HEADLESS_VERTEX_STRIDE: usize = 32;
const VVIDEO_PAGE_BYTES: usize = 4096;

/// Return the byte length of the latest cached, best-effort vGPU memory snapshot.
pub fn memory_snapshot_len() -> Result<usize, i32> {
    count_result(unsafe { trueos_vlayer_vram_snapshot_read(0, core::ptr::null_mut(), 0) })
}

/// Read bytes from the latest cached, best-effort vGPU memory snapshot.
pub fn read_memory_snapshot(offset: usize, out: &mut [u8]) -> Result<usize, i32> {
    if out.is_empty() {
        return Ok(0);
    }
    count_result(unsafe { trueos_vlayer_vram_snapshot_read(offset, out.as_mut_ptr(), out.len()) })
}

#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
#[repr(transparent)]
pub struct Capabilities(u64);

impl Capabilities {
    pub const BUFFER: Self = Self(1 << 0);
    pub const QUEUE: Self = Self(1 << 1);
    pub const TIMELINE: Self = Self(1 << 2);
    pub const COMPUTE: Self = Self(1 << 3);
    pub const RENDER: Self = Self(1 << 4);
    pub const COPY: Self = Self(1 << 5);
    pub const PRESENT: Self = Self(1 << 6);
    pub const DEFAULT: Self =
        Self(Self::BUFFER.0 | Self::QUEUE.0 | Self::TIMELINE.0 | Self::COMPUTE.0 | Self::RENDER.0);

    pub const fn from_bits(bits: u64) -> Self {
        Self(bits)
    }

    pub const fn bits(self) -> u64 {
        self.0
    }

    pub const fn contains(self, required: Self) -> bool {
        self.0 & required.0 == required.0
    }

    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
#[repr(u32)]
pub enum QueueClass {
    Render = 1,
    Compute = 2,
    Copy = 3,
}

#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
#[repr(C)]
pub struct DeviceInfo {
    pub capabilities: u64,
    pub epoch: u64,
    pub memory_used: u64,
    pub memory_quota: u64,
    pub buffer_count: u32,
    pub queue_count: u32,
    pub flags: u32,
    pub reserved: u32,
}

#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
#[repr(C)]
pub struct DeviceDiagnostics {
    pub copied_upload_bytes: u64,
    pub flushed_vvideo_bytes: u64,
    pub mapping_digest: u64,
    pub vvideo_buffers: u32,
    pub flags: u32,
}

impl DeviceDiagnostics {
    pub const FLAG_MAPPING_IDENTITY: u32 = 1 << 0;

    pub const fn mapping_identity(self) -> bool {
        self.flags & Self::FLAG_MAPPING_IDENTITY != 0
    }
}

impl DeviceInfo {
    pub const FLAG_LOST: u32 = 1 << 0;
    /// The resident renderer can execute the GS-backed `_ADJ` primitive
    /// topologies on the current physical adapter.
    pub const FLAG_ADJACENCY_TOPOLOGY_RENDERING: u32 = 1 << 1;
    /// The physical adapter supports the opt-in indexed 4× MSAA path.
    pub const FLAG_INDEXED_MSAA4: u32 = 1 << 2;
    /// The physical adapter supports the opt-in indexed 2× MSAA path.
    pub const FLAG_INDEXED_MSAA2: u32 = 1 << 3;
    /// The device can reuse native resources across indexed draws.
    pub const FLAG_INDEXED_STREAM_RESOURCES: u32 = 1 << 4;
    /// The indexed renderer can replace live Body Skin positions with a resident GPU result.
    pub const FLAG_EMOMODEL_LIVE_SKIN: u32 = 1 << 5;
    /// Live skin draws can omit XYZ for vertices owned by the GPU.
    pub const FLAG_EMOMODEL_PACKED_SKIN: u32 = 1 << 6;
    /// One native line-list draw with per-vertex color and reusable storage.
    pub const FLAG_COLORED_LINE_STREAM: u32 = 1 << 7;

    pub const fn is_lost(self) -> bool {
        self.flags & Self::FLAG_LOST != 0
    }

    pub const fn supports_adjacency_topology_rendering(self) -> bool {
        self.flags & Self::FLAG_ADJACENCY_TOPOLOGY_RENDERING != 0
    }

    pub const fn supports_indexed_msaa4(self) -> bool {
        self.flags & Self::FLAG_INDEXED_MSAA4 != 0
    }

    pub const fn supports_indexed_msaa2(self) -> bool {
        self.flags & Self::FLAG_INDEXED_MSAA2 != 0
    }

    pub const fn supports_indexed_stream_resources(self) -> bool {
        self.flags & Self::FLAG_INDEXED_STREAM_RESOURCES != 0
    }

    pub const fn supports_emomodel_live_skin(self) -> bool {
        self.flags & Self::FLAG_EMOMODEL_LIVE_SKIN != 0
    }

    pub const fn supports_emomodel_packed_skin(self) -> bool {
        self.flags & Self::FLAG_EMOMODEL_PACKED_SKIN != 0
    }

    pub const fn supports_colored_line_stream(self) -> bool {
        self.flags & Self::FLAG_COLORED_LINE_STREAM != 0
    }
}

#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
#[repr(C)]
pub struct BufferInfo {
    pub bytes: u64,
    pub usage: u32,
    pub flags: u32,
}

impl BufferInfo {
    pub const fn is_vvideo_mem(self) -> bool {
        self.flags & BUFFER_INFO_FLAG_VVIDEO_MEM != 0
    }
}
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
#[repr(C)]
pub struct FluxFlashAttnF32V1 {
    pub arena_buffer: u64,
    pub q_offset: u64,
    pub k_offset: u64,
    pub v_offset: u64,
    pub out_offset: u64,
    pub heads: u32,
    pub seq_len: u32,
    pub scale_bits: u32,
    pub reserved: u32,
}
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
#[repr(C)]
pub struct FluxQ8MatmulDp4aV1 {
    pub arena_buffer: u64,
    pub tiles_offset: u64,
    pub lhs_offset: u64,
    pub out_offset: u64,
    pub m: u32,
    pub kb: u32,
    pub n: u32,
    pub reserved: u32,
}
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
#[repr(C)]
pub struct FluxConv3x3F16V1 {
    pub arena_buffer: u64,
    pub inp_offset: u64,
    pub weights_offset: u64,
    pub bias_offset: u64,
    pub out_offset: u64,
    pub c_in: u32,
    pub c_out: u32,
    pub h: u32,
    pub w: u32,
    pub has_bias: u32,
    pub reserved: u32,
}
pub const FLUX_COMPUTE_OP_FLASH_ATTN_F32: u32 = 1;
pub const FLUX_COMPUTE_OP_Q8_MATMUL_DP4A: u32 = 2;
pub const FLUX_COMPUTE_OP_CONV3X3_F16: u32 = 3;
pub const FLUX_BATCH_MAX_DESCS: usize = 32;
pub const FLUX_BATCH_MAX_TIMEOUT_MS: u32 = 15_000;
pub const FLUX_BATCH_STATUS_PENDING: u32 = 0;
pub const FLUX_BATCH_STATUS_DONE: u32 = 1;
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
#[repr(C)]
pub struct FluxComputeDescV1 {
    pub op: u32,
    pub flags: u32,
    pub off0: u64,
    pub off1: u64,
    pub off2: u64,
    pub off3: u64,
    pub p0: u32,
    pub p1: u32,
    pub p2: u32,
    pub p3: u32,
    pub p4: u32,
    pub reserved: u32,
}
const _: () = assert!(core::mem::size_of::<FluxComputeDescV1>() == 64);
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
#[repr(C)]
pub struct FluxBatchSubmitV1 {
    pub arena_buffer: u64,
    pub desc_count: u32,
    pub flags: u32,
}
const _: () = assert!(core::mem::size_of::<FluxBatchSubmitV1>() == 16);
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
#[repr(C)]
pub struct FluxBatchPollV1 {
    pub seq: u64,
    pub timeout_ms: u32,
    pub reserved: u32,
}
const _: () = assert!(core::mem::size_of::<FluxBatchPollV1>() == 16);
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
#[repr(C)]
pub struct BufferSlice {
    pub buffer: u64,
    pub offset: u64,
    pub bytes: u64,
}

#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
#[repr(C)]
pub struct SurfaceInfo {
    pub surface: u64,
    pub bytes: u64,
    pub width: u32,
    pub height: u32,
    pub pitch: u32,
    pub format: u32,
}

#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
#[repr(C)]
pub struct IndexedDraw {
    pub surface: u64,
    pub pipeline: u64,
    pub vertex_buffer: u64,
    pub index_buffer: u64,
    pub vertex_offset: u64,
    pub index_offset: u64,
    pub index_count: u32,
    pub first_index: u32,
    pub base_vertex: i32,
    pub clear_rgba8_srgb: u32,
    /// Zero preserves the legacy triangle list. Explicit triangle lists and
    /// native quad lists are supported; all other values are rejected.
    /// This occupies the former zero-reserved word without changing layout.
    pub topology: u32,
    /// Optional buffer-backed tightly packed RGBA8 sampled texture.
    pub sampled_texture: u64,
    pub texture_width: u32,
    pub texture_height: u32,
    pub texture_pitch: u32,
    pub sampler_flags: u32,
    /// INDEXED_DRAW_* flags. Zero keeps the original clear + depth-tested draw.
    pub texture_reserved: u32,
}

/// Continue an existing UI4 frame in painter order, without clearing or depth.
/// Sampled pixels are cached until write_buffer or destruction; the pixel
/// buffer must have MAP_WRITE-only usage.
pub const INDEXED_DRAW_LOAD_COLOR: u32 = 1;
/// Use persistent D32 storage owned by this device and UI4 drawable.
pub const INDEXED_DRAW_DRAWABLE_DEPTH: u32 = 1 << 1;
pub const INDEXED_DRAW_DEPTH_TEST: u32 = 1 << 2;
pub const INDEXED_DRAW_DEPTH_WRITE: u32 = 1 << 3;
/// Clear drawable depth: fullscreen to 1 before a regular draw, or at
/// submitted vertex Z within GEOMETRY_CLEAR coverage. Independent of color.
pub const INDEXED_DRAW_CLEAR_DEPTH: u32 = 1 << 4;
/// Clear only fragments covered by the submitted geometry, using constant
/// clear_rgba8_srgb and vertex Z. No fullscreen prepass or sampled shading.
/// LOAD_COLOR preserves color; CLEAR_DEPTH writes depth with ALWAYS comparison.
/// Without CLEAR_DEPTH, depth is untouched. Ordinary draw depth flags are invalid.
pub const INDEXED_DRAW_GEOMETRY_CLEAR: u32 = 1 << 5;
/// Opt into 4× multisampling for a standalone, textured triangle-list draw
/// that clears color and uses the transient depth buffer. Requires an adapter
/// reporting support and a drawable within the declared extent.
pub const INDEXED_DRAW_MSAA4: u32 = 1 << 6;
/// Opt into 2× multisampling under the same single-draw contract as 4×.
pub const INDEXED_DRAW_MSAA2: u32 = 1 << 7;
pub const INDEXED_DRAW_MSAA_MASK: u32 = INDEXED_DRAW_MSAA2 | INDEXED_DRAW_MSAA4;
pub const INDEXED_MSAA_MAX_WIDTH: u32 = 2560;
pub const INDEXED_MSAA_MAX_HEIGHT: u32 = 1440;
/// Admit a full 2560×1440 drawable within the per-axis limits.
pub const INDEXED_MSAA_MAX_PIXELS: u32 = INDEXED_MSAA_MAX_WIDTH * INDEXED_MSAA_MAX_HEIGHT;
pub const INDEXED_MSAA4_MAX_WIDTH: u32 = INDEXED_MSAA_MAX_WIDTH;
pub const INDEXED_MSAA4_MAX_HEIGHT: u32 = INDEXED_MSAA_MAX_HEIGHT;

pub const fn indexed_msaa_extent_supported(width: u32, height: u32) -> bool {
    width != 0
        && height != 0
        && width <= INDEXED_MSAA_MAX_WIDTH
        && height <= INDEXED_MSAA_MAX_HEIGHT
        && width * height <= INDEXED_MSAA_MAX_PIXELS
}

pub const fn indexed_msaa4_extent_supported(width: u32, height: u32) -> bool {
    indexed_msaa_extent_supported(width, height)
}

/// GL comparison ordinal (NEVER through ALWAYS), not an Intel packet encoding.
pub const INDEXED_DRAW_DEPTH_COMPARE_SHIFT: u32 = 8;
pub const INDEXED_DRAW_DEPTH_COMPARE_MASK: u32 = 7 << INDEXED_DRAW_DEPTH_COMPARE_SHIFT;
/// Reuse native resources for a standalone textured triangle draw that clears
/// color and uses transient depth. Requires indexed stream resource support.
pub const INDEXED_DRAW_STREAM_RESOURCES: u32 = 1 << 11;
/// Live skin submit only. Vertices are packed in index order: UV for each
/// registered skin row and XYZUV for all other rows. The stream starts at
/// offset zero, and `vertex_offset` carries its byte length in this mode.
pub const INDEXED_DRAW_EMOMODEL_PACKED_SKIN: u32 = 1 << 12;
pub const INDEXED_DRAW_FLAGS_ALL: u32 = INDEXED_DRAW_LOAD_COLOR
    | INDEXED_DRAW_DRAWABLE_DEPTH
    | INDEXED_DRAW_DEPTH_TEST
    | INDEXED_DRAW_DEPTH_WRITE
    | INDEXED_DRAW_CLEAR_DEPTH
    | INDEXED_DRAW_DEPTH_COMPARE_MASK
    | INDEXED_DRAW_GEOMETRY_CLEAR
    | INDEXED_DRAW_MSAA_MASK
    | INDEXED_DRAW_STREAM_RESOURCES;

pub const fn indexed_draw_flags_valid(flags: u32) -> bool {
    if flags & INDEXED_DRAW_STREAM_RESOURCES != 0 {
        return matches!(
            flags & !INDEXED_DRAW_STREAM_RESOURCES,
            0 | INDEXED_DRAW_MSAA2 | INDEXED_DRAW_MSAA4
        );
    }
    if flags & INDEXED_DRAW_MSAA_MASK != 0 {
        return matches!(flags, INDEXED_DRAW_MSAA2 | INDEXED_DRAW_MSAA4);
    }
    flags & !INDEXED_DRAW_FLAGS_ALL == 0
        && (flags
            & !(INDEXED_DRAW_LOAD_COLOR
                | INDEXED_DRAW_DRAWABLE_DEPTH
                | INDEXED_DRAW_GEOMETRY_CLEAR)
            == 0
            || flags & INDEXED_DRAW_DRAWABLE_DEPTH != 0)
        && (flags & INDEXED_DRAW_DEPTH_WRITE == 0 || flags & INDEXED_DRAW_DEPTH_TEST != 0)
        && (flags & INDEXED_DRAW_GEOMETRY_CLEAR == 0
            || (flags
                & (INDEXED_DRAW_DEPTH_TEST
                    | INDEXED_DRAW_DEPTH_WRITE
                    | INDEXED_DRAW_DEPTH_COMPARE_MASK)
                == 0
                && (flags & INDEXED_DRAW_DRAWABLE_DEPTH == 0
                    || flags & INDEXED_DRAW_CLEAR_DEPTH != 0)
                && (flags & INDEXED_DRAW_LOAD_COLOR == 0 || flags & INDEXED_DRAW_CLEAR_DEPTH != 0)))
}

pub const MAX_INDEXED_BATCH_DRAWS: usize = 16;
/// Fixed V2 wire capacity; active submissions use the smaller limit below.
/// V1 remains at 16 for ABI compatibility.
pub const MAX_INDEXED_BATCH_V2_DRAWS: usize = 600;
/// Resident renderer state-slot capacity. Split larger ordered worklists,
/// using LOAD_COLOR for continuation batches; the wire array stays at 600.
pub const MAX_INDEXED_BATCH_V2_SUBMIT_DRAWS: usize = 340;
/// WC3 CPU geometry preparation feeds one ordered GPU raster frame.
pub const MAX_PREPARED_RASTER_DRAWS: usize = 600;
/// Active submission limit imposed by the resident renderer's state slots.
/// The fixed 600-entry ABI array remains unchanged for wire compatibility.
pub const MAX_PREPARED_RASTER_SUBMIT_DRAWS: usize = 340;

#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
#[repr(C)]
pub struct PreparedRasterDrawV1 {
    /// Byte offsets into the batch's shared vertex and index buffers.
    pub vertex_offset: u64,
    pub state_offset: u64,
    pub index_offset: u64,
    pub texture: u64,
    pub index_count: u32,
    pub texture_width: u32,
    pub texture_height: u32,
    pub texture_pitch: u32,
    pub sampler_flags: u32,
    pub flags: u32,
    pub clear_rgba8: u32,
    pub reserved: u32,
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
#[repr(C)]
pub struct PreparedRasterBatchV1 {
    pub surface: u64,
    pub pipeline: u64,
    pub vertex_buffer: u64,
    pub index_buffer: u64,
    pub draw_count: u32,
    pub reserved: u32,
    pub draws: [PreparedRasterDrawV1; MAX_PREPARED_RASTER_DRAWS],
}

impl Default for PreparedRasterBatchV1 {
    fn default() -> Self {
        Self {
            surface: 0,
            pipeline: 0,
            vertex_buffer: 0,
            index_buffer: 0,
            draw_count: 0,
            reserved: 0,
            draws: [PreparedRasterDrawV1::default(); MAX_PREPARED_RASTER_DRAWS],
        }
    }
}
/// Set in draws[0].reserved to overlay an already acquired UI4 frame.
/// Other draws must not set this bit. Offscreen submissions reject it.
/// Lower bits retain the existing POINT_LIST width encoding.
pub const INDEXED_BATCH_V2_LOAD_COLOR: u32 = 1 << 31;
/// Set in `IndexedBatchDrawV2::reserved` to rasterize a native LINE_LIST at 1 px.
pub const INDEXED_BATCH_V2_LINE_WIDTH_1PX: u32 = 1 << 30;

/// Largest integer point width accepted through `IndexedBatchDrawV2::reserved`.
/// Zero selects the renderer default; nonzero values are valid only for
/// `PRIMITIVE_TOPOLOGY_POINT_LIST`.
pub const MAX_INDEXED_DRAW_POINT_WIDTH_PX: u32 = 255;

/// Encode an explicit integer point width without changing the stable V2 wire
/// layout. The broker validates that this is used only with POINT_LIST draws.
pub const fn indexed_draw_point_width_px(width_px: u8) -> u32 {
    width_px as u32
}
pub const PRIMITIVE_TOPOLOGY_POINT_LIST: u32 = 1;
pub const PRIMITIVE_TOPOLOGY_LINE_LIST: u32 = 2;
pub const PRIMITIVE_TOPOLOGY_LINE_STRIP: u32 = 3;
pub const PRIMITIVE_TOPOLOGY_TRIANGLE_LIST: u32 = 4;
pub const PRIMITIVE_TOPOLOGY_TRIANGLE_STRIP: u32 = 5;
pub const PRIMITIVE_TOPOLOGY_TRIANGLE_FAN: u32 = 6;
/// Intel `3DPRIM_QUADLIST` / `3DSTATE_VF_TOPOLOGY` value 0x07. Every four
/// consecutive vertices form one independent quad.
pub const PRIMITIVE_TOPOLOGY_QUAD_LIST: u32 = 7;
/// Intel `3DPRIM_QUADSTRIP` / `3DSTATE_VF_TOPOLOGY` value 0x08. Each pair of
/// vertices after the first pair completes one connected four-vertex quad.
pub const PRIMITIVE_TOPOLOGY_QUAD_STRIP: u32 = 8;
/// Intel `3DPRIM_LINELIST_ADJ` / `3DSTATE_VF_TOPOLOGY` value 0x09. Four
/// vertices describe one line plus its two adjacent-only neighbours.
pub const PRIMITIVE_TOPOLOGY_LINE_LIST_ADJ: u32 = 0x09;
/// Intel `3DPRIM_LINESTRIP_ADJ` / `3DSTATE_VF_TOPOLOGY` value 0x0A. The
/// first and last input vertices are adjacent-only strip endpoints.
pub const PRIMITIVE_TOPOLOGY_LINE_STRIP_ADJ: u32 = 0x0a;
/// Intel `3DPRIM_TRILIST_ADJ` / `3DSTATE_VF_TOPOLOGY` value 0x0B. Every six
/// vertices describe one triangle and its three edge neighbours.
pub const PRIMITIVE_TOPOLOGY_TRIANGLE_LIST_ADJ: u32 = 0x0b;
/// Intel `3DPRIM_TRISTRIP_ADJ` / `3DSTATE_VF_TOPOLOGY` value 0x0C. Even
/// input vertices form the strip; odd vertices are adjacency-only data.
pub const PRIMITIVE_TOPOLOGY_TRIANGLE_STRIP_ADJ: u32 = 0x0c;
/// Intel `3DPRIM_RECTLIST` / `3DSTATE_VF_TOPOLOGY` value 0x0F. Every three
/// vertices specify one screen-aligned rectangle; hardware derives its fourth
/// corner.
pub const PRIMITIVE_TOPOLOGY_RECT_LIST: u32 = 0x0f;
/// TRUEOS V2 `LINE_LOOP` geometry type. Gen12 has no corresponding VF
/// assembly value, so submission materializes the final-to-first edge and
/// emits the immutable result as a hardware line strip.
pub const PRIMITIVE_TOPOLOGY_LINE_LOOP: u32 = 0x10;

/// One indexed range in a single-target, single-pipeline render-pass batch.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
#[repr(C)]
pub struct IndexedBatchDraw {
    pub index_count: u32,
    pub first_index: u32,
    pub base_vertex: i32,
    /// Linear fragment color encoded to the target's RGBA8 sRGB bytes.
    pub rgba8_srgb: u32,
}

/// Bounded render-pass batch used by custom WGPU backends. All ranges share
/// one surface, pipeline and vertex/index binding, matching ordinary repeated
/// `draw_indexed` calls inside one WebGPU render pass.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
#[repr(C)]
pub struct IndexedDrawBatch {
    pub surface: u64,
    pub pipeline: u64,
    pub vertex_buffer: u64,
    pub index_buffer: u64,
    pub vertex_offset: u64,
    pub index_offset: u64,
    pub clear_rgba8_srgb: u32,
    pub draw_count: u32,
    pub draws: [IndexedBatchDraw; MAX_INDEXED_BATCH_DRAWS],
}

/// Versioned mixed-topology draw. The original indexed-batch ABI remains
/// triangle-list-only and unchanged.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
#[repr(C)]
pub struct IndexedBatchDrawV2 {
    pub index_count: u32,
    pub first_index: u32,
    pub base_vertex: i32,
    pub rgba8_srgb: u32,
    pub topology: u32,
    /// POINT_LIST integer pixel width in the low bits; zero selects default.
    /// LINE_LIST may set [`INDEXED_BATCH_V2_LINE_WIDTH_1PX`].
    /// The first draw may also set [`INDEXED_BATCH_V2_LOAD_COLOR`] for the batch.
    /// These options share the original reserved word to preserve the V2 wire layout.
    pub reserved: u32,
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
#[repr(C)]
pub struct IndexedDrawBatchV2 {
    pub surface: u64,
    pub pipeline: u64,
    pub vertex_buffer: u64,
    pub index_buffer: u64,
    pub vertex_offset: u64,
    pub index_offset: u64,
    pub clear_rgba8_srgb: u32,
    pub draw_count: u32,
    pub draws: [IndexedBatchDrawV2; MAX_INDEXED_BATCH_V2_DRAWS],
}

impl Default for IndexedDrawBatchV2 {
    fn default() -> Self {
        Self {
            surface: 0,
            pipeline: 0,
            vertex_buffer: 0,
            index_buffer: 0,
            vertex_offset: 0,
            index_offset: 0,
            clear_rgba8_srgb: 0,
            draw_count: 0,
            draws: [IndexedBatchDrawV2::default(); MAX_INDEXED_BATCH_V2_DRAWS],
        }
    }
}

pub const MAX_RETAINED_TRANSFORM_SEEDS: usize = 4;
/// Buffer-backed V3 scenes keep the four-inline-seed V1/V2 ABI unchanged.
pub const MAX_RETAINED_SCENE_INSTANCES: usize = 8192;
pub const MAX_RETAINED_SCENE_DRAWS: usize = 4;
pub const MAX_RETAINED_STATIC_DRAWS: usize = 3;
/// Fixed role order in the retained material descriptor. A zero texture ID is
/// an absent optional glTF map; every nonzero ID is validated as part of the
/// same owner-scoped submission.
pub const RETAINED_MATERIAL_TEXTURE_COUNT: usize = 5;
pub const RETAINED_MATERIAL_BASE_COLOR: usize = 0;
pub const RETAINED_MATERIAL_METALLIC_ROUGHNESS: usize = 1;
pub const RETAINED_MATERIAL_EMISSIVE: usize = 2;
pub const RETAINED_MATERIAL_OCCLUSION: usize = 3;
pub const RETAINED_MATERIAL_NORMAL: usize = 4;
pub const RETAINED_VERTEX_LAYOUT_POS_NORMAL: u32 = 0;
/// Native POINT_LIST tornado. Two Float3 inputs: phase/height/radius and offset.
/// Camera jitter_frame[2] supplies elapsed seconds; color is shader constant.
/// Maxpix reserves inverse_view_projection columns for four pointer records
/// [x, y, integrated motion seconds, active], and previous_view_projection
/// columns for [held buttons, pressed buttons, released buttons, wheel].
/// jitter_frame[3] carries native SF PointWidth as an integer U8.3 value:
/// 0 selects 1px; 1..=2047 selects 0.125..=255.875px.
/// Layout 11 versions pointer/raster inputs: older kernels must reject it
/// rather than silently running the original time-only layout-10 shader.
pub const RETAINED_VERTEX_LAYOUT_MAXPIX_TORNADO: u32 = 11;
/// Five four-point wing outline patches. Each point is [x, y, straight_edge].
/// The bfly shader uses jitter_frame.xy for the surface size and .z for time.
pub const RETAINED_VERTEX_LAYOUT_BFLY_PATCHES: u32 = 12;
/// Three open cubic patches and one shared hinge connector, with four
/// `[x, y, straight_edge]` control vertices in each patch.
pub const RETAINED_VERTEX_LAYOUT_BFLY_OPEN_PATCHES: u32 = 13;
/// Uses the open patches with a shader-read frame payload carried in RetainedCamera.
/// previous_view_projection[11] is the whole butterfly count in 8..=80.
/// The renderer issues two patch instances per butterfly.
pub const RETAINED_VERTEX_LAYOUT_BFLY_FLOCK: u32 = 14;
/// Open wing patches with independently growing butterflies. Uses the same
/// instance count lane as layout 14, with separate shader motion records.
pub const RETAINED_VERTEX_LAYOUT_BFLY_GROWING_FLOCK: u32 = 15;
/// Growing flock with colored segments and timed layout swaps. The swap
/// clock in seconds is carried in previous_view_projection[12].
pub const RETAINED_VERTEX_LAYOUT_BFLY_SWAPPING_FLOCK: u32 = 16;
/// Swapping flock with a fading outline mask from the previous published frame.
pub const RETAINED_VERTEX_LAYOUT_BFLY_TRAIL_FLOCK: u32 = 17;
/// Swapping flock with size-tiered R8 smoke revealed by downstroke trails.
pub const RETAINED_VERTEX_LAYOUT_BFLY_SMOKE_FLOCK: u32 = 18;
/// The downstroke trail uses the high-resolution R8 cloud mask.
pub const RETAINED_VERTEX_LAYOUT_BFLY_CLOUD_FLOCK: u32 = 19;
/// A wider downstroke trail using the same resident R8 cloud mask.
pub const RETAINED_VERTEX_LAYOUT_BFLY_CLOUD_TRAIL_FLOCK: u32 = 20;
/// Both wing outlines in one draw, with shape selection in the flock records.
/// The 10 patches carry `[x, y, shape * 2 + straight_edge]` controls.
/// Set `previous_view_projection[14]` to 1.0 to skip sourcing the prior frame.
pub const RETAINED_VERTEX_LAYOUT_BFLY_MIXED_TRAIL_FLOCK: u32 = 21;
/// The same mixed flock with projected-tier R8 smoke downstroke trails.
pub const RETAINED_VERTEX_LAYOUT_BFLY_MIXED_SMOKE_FLOCK: u32 = 22;
/// The same mixed flock with the wider R8 cloud downstroke trail.
pub const RETAINED_VERTEX_LAYOUT_BFLY_MIXED_CLOUD_TRAIL_FLOCK: u32 = 23;
/// A filled flock using 12 four-point patches and the same camera records.
/// Each `[x, y, patch_kind]` point carries a fill patch tag without a history pass.
pub const RETAINED_VERTEX_LAYOUT_BFLY_FILLED_FLOCK: u32 = 24;
/// Filled closed wing contours using 10 four-point patches and no history pass.
pub const RETAINED_VERTEX_LAYOUT_BFLY_INSET_FILL_FLOCK: u32 = 25;
/// Inset fill and projected-width outline share the same 10 contour patches.
pub const RETAINED_VERTEX_LAYOUT_BFLY_OUTLINED_INSET_FLOCK: u32 = 26;
/// The outlined inset followed by the original RGB outlines in one frame.
/// The two consecutive 40-control sections each use local indices 0 through 39.
pub const RETAINED_VERTEX_LAYOUT_BFLY_LAYERED_FLOCK: u32 = 27;
/// Mixed Bfly control points used for swept ribbons and the live RGB outlines.
pub const RETAINED_VERTEX_LAYOUT_BFLY_TWILIGHT_FLOCK: u32 = 28;
/// Closed Bfly contours, textured wake ribbons, and matching live outlines.
/// Patch tags use bit 0 for the closure, bit 2 for artwork, and bits 3+ for cubic order.
/// `previous_view_projection[13..16]` contains Sunrise, Twilight, and Universe weights.
pub const RETAINED_VERTEX_LAYOUT_BFLY_SUNRISE_FLOCK: u32 = 29;
/// Textured wake behind the layered inset and original outlines.
/// Three 40-control sections contain the closed inset, original outline, and tagged wake.
/// Each section uses local indices 0 through 39. Wake weights match the Sunrise layout.
pub const RETAINED_VERTEX_LAYOUT_BFLY_LAYERED_WAKE_FLOCK: u32 = 30;
pub const RETAINED_TOPOLOGY_BFLY_PATCHLIST_4: u32 = 0x23;
/// Experimental baked beveled cube: one Float3 origin, 44 zero indices.
/// Only valid with RETAINED_TOPOLOGY_CUBE_PATCHLIST_1. HS expands each patch
/// to three control points; this is not arbitrary PATCHLIST shader admission.
/// Version/layout 9 adds a material showcase when bits 13 and 14 are both set;
/// bits 0..2 select one of six built-in metallic/roughness finish records.
/// It retains custom opaque RGB555 (bit 15 set, RGB in bits 0..14).
/// Custom color overrides all other low-bit modes and requires draw group 0.
/// Flags: cubie ID in bits 0..4, palette 0x100, transparent 0x200,
/// selected face in bits 10..12. V3 requires positive uniform scale and
/// default materials. Older kernels must reject layout 9.
pub const RETAINED_VERTEX_LAYOUT_CUBE_PATCH_SEED: u32 = 9;
pub const RETAINED_TOPOLOGY_CUBE_PATCHLIST_1: u32 = 0x20;
pub const RETAINED_VERTEX_LAYOUT_POS_NORMAL_UV: u32 = 1;
/// Position3, normal3, UV2, and tangent4 (including handedness), 48 bytes.
pub const RETAINED_VERTEX_LAYOUT_POS_NORMAL_UV_TANGENT: u32 = 2;
/// PBR48 with UV.u fetched per instance from its original compacted index.
/// Uses a nearest-filtered 256-column atlas (0..254 instances); UV.v remains
/// authored at byte 28. The geometry and original PBR shader stay shared.
pub const RETAINED_VERTEX_LAYOUT_POS_NORMAL_UV_TANGENT_INSTANCE_PALETTE: u32 = 3;
pub const RETAINED_MATERIAL_FLAG_DOUBLE_SIDED: u32 = 1 << 2;
/// Use nearest min/mag filtering for this PBR material (LOD0, sRGB unchanged).
pub const RETAINED_MATERIAL_FLAG_NEAREST: u32 = 1 << 3;
/// Retained mesh topology field flag: honor glTF material `doubleSided` by
/// disabling fixed-function face culling for this mesh. The topology remains
/// in the low bits, keeping this cross-process descriptor ABI at 48 bytes.
pub const RETAINED_MESH_FLAG_DOUBLE_SIDED: u32 = 1 << 31;

#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
#[repr(transparent)]
pub struct RetainedMesh(u64);

#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
#[repr(C)]
pub struct RetainedMeshDescriptor {
    pub vertex_buffer: u64,
    pub index_buffer: u64,
    pub vertex_offset: u64,
    pub index_offset: u64,
    pub vertex_count: u32,
    pub index_count: u32,
    pub vertex_layout: u32,
    /// One of the `PRIMITIVE_TOPOLOGY_*` constants. A zero value is accepted
    /// as the pre-topology ABI's triangle-list default.
    pub topology: u32,
}

/// Exact compact input consumed by the authenticated retained-transform
/// artifact. Matrices, compaction, and indirect records remain GPU-authored.
#[derive(Copy, Clone, Debug, Default, PartialEq)]
#[repr(C)]
pub struct RetainedTransformSeed {
    pub translation: [f32; 3],
    pub scale: [f32; 3],
    pub rotation: [f32; 4],
    pub local_radius: f32,
    pub previous_translation: [f32; 3],
    pub draw_group: u32,
    pub flags: u32,
}

/// Camera block consumed verbatim by the retained native vertex shader.
/// Matrices are column-major `mat4x4<f32>` values, matching WGSL and the
/// Helio shader artifact.  Keeping it in the frame request lets retained
/// model transforms remain object/world-space TRS instead of folding a
/// camera projection into each object.
#[derive(Copy, Clone, Debug, Default, PartialEq)]
#[repr(C)]
pub struct RetainedCamera {
    pub view: [f32; 16],
    pub projection: [f32; 16],
    pub view_projection: [f32; 16],
    pub inverse_view_projection: [f32; 16],
    pub position_near: [f32; 4],
    pub forward_far: [f32; 4],
    pub jitter_frame: [f32; 4],
    pub previous_view_projection: [f32; 16],
}

/// One atomically validated retained material submission.
///
/// Images remain individual owner-scoped vmedia resources so their lifetime
/// can be reclaimed independently by the application. This descriptor is the
/// render-time bundle: it keeps their roles and scalar emissive factor in one
/// ABI value, and never negotiates map residency one texture at a time.
#[derive(Copy, Clone, Debug, Default, PartialEq)]
#[repr(C)]
pub struct RetainedMaterial {
    pub textures: [u64; RETAINED_MATERIAL_TEXTURE_COUNT],
    pub emissive_factor: [f32; 3],
    pub reserved: u32,
}

#[derive(Copy, Clone, Debug, Default, PartialEq)]
#[repr(C)]
pub struct RetainedFrameSubmit {
    pub surface: u64,
    pub mesh: u64,
    /// Owner-scoped generation-checked vmedia material bundle. A POS_NORMAL_UV
    /// retained mesh requires the base-color slot; remaining glTF slots are
    /// optional but, when present, are validated together.
    pub material: RetainedMaterial,
    pub static_vertex_buffer: u64,
    pub static_index_buffer: u64,
    pub static_vertex_offset: u64,
    pub static_index_offset: u64,
    pub clear_rgba8_srgb: u32,
    pub seed_count: u32,
    pub static_draw_count: u32,
    // Static LINE_LIST draws accept 2..=128 indices (even counts only).
    /// Caller-owned content token for `static_vertex_buffer`. Advance it
    /// after rewriting any static vertex payload so a retained mesh refreshes
    /// its resident copy in place. Indices and draw identity remain immutable.
    pub static_vertex_revision: u32,
    /// Live camera data for the native retained vertex shader.
    pub camera: RetainedCamera,
    pub seeds: [RetainedTransformSeed; MAX_RETAINED_TRANSFORM_SEEDS],
    pub static_draws: [IndexedBatchDrawV2; MAX_RETAINED_STATIC_DRAWS],
}

/// Unlit, independently textured draw groups over one retained mesh. Each
/// inline transform selects its matching range and texture; repeated IDs share
/// a video frame without another decoder. Uses POS_NORMAL_UV (32-byte vertices).
#[derive(Copy, Clone, Debug, Default, PartialEq)]
#[repr(C)]
pub struct RetainedTexturedFrameV1 {
    pub frame: RetainedFrameSubmit,
    pub ranges: [RetainedDrawRange; 4],
    pub textures: [u64; 4],
}

/// Scalar inputs for the retained opaque metallic-roughness material shader.
/// Texture IDs remain in the nested frame's owner-scoped material bundle.
/// DOUBLE_SIDED and NEAREST are accepted in flags; reserved must be zero.
#[derive(Copy, Clone, Debug, PartialEq)]
#[repr(C)]
pub struct RetainedMaterialParameters {
    pub base_color_factor: [f32; 4],
    pub emissive_factor: [f32; 3],
    pub normal_scale: f32,
    pub metallic_factor: f32,
    pub roughness_factor: f32,
    pub occlusion_strength: f32,
    pub alpha_cutoff: f32,
    pub flags: u32,
    pub reserved: [u32; 3],
}

impl Default for RetainedMaterialParameters {
    fn default() -> Self {
        Self {
            base_color_factor: [1.0; 4],
            emissive_factor: [0.0; 3],
            normal_scale: 1.0,
            metallic_factor: 1.0,
            roughness_factor: 1.0,
            occlusion_strength: 1.0,
            alpha_cutoff: 0.5,
            flags: 0,
            reserved: [0; 3],
        }
    }
}

/// Versioned extension of the stable V1 retained frame. V2 requires a
/// POS_NORMAL_UV_TANGENT mesh and supplies all factors through this extension;
/// the legacy frame.material.emissive_factor must remain zero.
#[derive(Copy, Clone, Debug, Default, PartialEq)]
#[repr(C)]
pub struct RetainedFrameSubmitV2 {
    pub frame: RetainedFrameSubmit,
    pub material_parameters: RetainedMaterialParameters,
}

/// Index range within one resident mesh. All ranges share its material contract.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
#[repr(C)]
pub struct RetainedDrawRange {
    pub first_index: u32,
    pub index_count: u32,
}
/// Scene with up to 8192 buffer-backed TRS seeds and four index ranges.
/// Supports PBR, or the dedicated cube-patch v2 contract with default material
/// parameters and exactly one full 44-index range.
/// Inline frame seeds/count must be zero. The seed buffer contains tightly
/// packed 64-byte RetainedTransformSeed rows and requires MAP_READ usage.
/// Each seed's draw_group selects a range; flags[31:16] selects its contiguous
/// group-local slot. Remaining range entries and reserved must be zero.
/// Floats must be finite, scale/radius nonnegative, and the quaternion must
/// have finite squared length greater than 1e-12 (the GPU normalizes it).
#[derive(Copy, Clone, Debug, Default, PartialEq)]
#[repr(C)]
pub struct RetainedFrameSubmitV3 {
    pub frame: RetainedFrameSubmitV2,
    pub seed_buffer: u64,
    pub seed_offset: u64,
    pub seed_count: u32,
    pub draw_count: u32,
    pub draws: [RetainedDrawRange; MAX_RETAINED_SCENE_DRAWS],
    pub reserved: [u32; 2],
}
/// A retained textured scene plus opaque baked cube instances in one depth pass.
/// Cube seeds use the same RGB555 flags and uniform scale as V3 asset placement.
#[derive(Copy, Clone, Debug, Default, PartialEq)]
#[repr(C)]
pub struct RetainedCubeDraw {
    pub mesh: u64,
    pub seed_buffer: u64,
    pub seed_offset: u64,
    pub seed_count: u32,
    pub reserved: u32,
}
#[derive(Copy, Clone, Debug, Default, PartialEq)]
#[repr(C)]
pub struct RetainedFrameSubmitV4 {
    pub frame: RetainedFrameSubmitV2,
    pub cubes: RetainedCubeDraw,
}

#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
#[repr(C)]
pub struct TimelinePoint {
    pub value: u64,
    pub physical_serial: u64,
}

#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
#[repr(C)]
pub struct TimelineStatus {
    pub submitted: u64,
    pub completed: u64,
    pub failures: u64,
    pub last_physical_serial: u64,
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
#[repr(transparent)]
pub struct Device(u64);

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
#[repr(transparent)]
pub struct Buffer(u64);

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
#[repr(transparent)]
pub struct ShaderModule(u64);

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
#[repr(transparent)]
pub struct RenderPipeline(u64);

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
#[repr(transparent)]
pub struct Surface(u64);

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct Queue {
    device: Device,
    handle: u64,
}

/// Page-granular VM memory that is simultaneously CPU mapped through VMX and
/// GPU mapped through the owning device's PPGTT. The GPU address remains
/// opaque; callers can only form bounds-checked slices.
pub struct VVideoMem {
    device: Device,
    buffer: Buffer,
    ptr: NonNull<u8>,
    requested_bytes: usize,
    mapped_bytes: usize,
    layout: Layout,
}

// SAFETY: VVideoMem uniquely owns a page-aligned allocation until Drop, and
// the broker keeps that allocation pinned while GPU work is in flight. Shared
// methods expose only opaque slices/cache operations; forming a CPU reference
// requires an exclusive `&mut VVideoMem` borrow.
unsafe impl Send for VVideoMem {}
unsafe impl Sync for VVideoMem {}

/// Types that may be viewed directly in zeroed vVideoMem storage.
///
/// # Safety
///
/// Every bit pattern must be valid and the type must have no drop glue.
pub unsafe trait VVideoPod: Copy {}

macro_rules! impl_vvideo_pod {
    ($($ty:ty),* $(,)?) => { $(unsafe impl VVideoPod for $ty {})* };
}
impl_vvideo_pod!(u8, u16, u32, u64, i8, i16, i32, i64, f32, f64);

/// One-shot native render into a tightly packed RGBA8 readback buffer.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
#[repr(C)]
pub struct OffscreenIndexedBatchV1 {
    pub output_buffer: u64,
    pub width: u32,
    pub height: u32,
    pub batch: IndexedDrawBatchV2,
}

/// One depth-tested indexed draw into an ordinary RGBA8 readback buffer.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
#[repr(C)]
pub struct OffscreenIndexedDrawV1 {
    pub output_buffer: u64,
    pub width: u32,
    pub height: u32,
    pub draw: IndexedDraw,
}

impl Device {
    pub fn open(requested: Capabilities) -> Result<Self, i32> {
        let mut handle = 0u64;
        let rc = unsafe { vcabi::trueos_cabi_vgpu_open(requested.bits(), &mut handle) };
        rc_result(rc)?;
        if handle == 0 {
            return Err(ERR_BAD_HANDLE);
        }
        Ok(Self(handle))
    }

    pub const fn raw(self) -> u64 {
        self.0
    }

    pub fn info(self) -> Result<DeviceInfo, i32> {
        let mut info = DeviceInfo::default();
        rc_result(unsafe { vcabi::trueos_cabi_vgpu_device_info(self.0, &mut info) })?;
        Ok(info)
    }

    pub fn diagnostics(self) -> Result<DeviceDiagnostics, i32> {
        let mut diagnostics = DeviceDiagnostics::default();
        rc_result(unsafe { vcabi::trueos_cabi_vgpu_device_diagnostics(self.0, &mut diagnostics) })?;
        Ok(diagnostics)
    }

    pub fn create_buffer(self, bytes: usize, usage: u32) -> Result<Buffer, i32> {
        let mut handle = 0u64;
        rc_result(unsafe {
            vcabi::trueos_cabi_vgpu_buffer_create(self.0, bytes, usage, &mut handle)
        })?;
        Ok(Buffer(handle))
    }

    pub fn call_scalar_f32_v1(
        self,
        code: Buffer,
        bytes: usize,
        a: f32,
        b: f32,
    ) -> Result<f32, i32> {
        let mut result = 0.0;
        rc_result(unsafe {
            vcabi::trueos_cabi_vgpu_scalar_f32_v1(self.0, code.0, bytes, a, b, &mut result)
        })?;
        Ok(result)
    }
#[allow(clippy::too_many_arguments)]
    pub fn flux_flash_attn_f32_v1(
        self,
        arena: &VVideoMem,
        q_offset: usize,
        k_offset: usize,
        v_offset: usize,
        out_offset: usize,
        heads: u32,
        seq_len: u32,
        scale: f32,
    ) -> Result<(), i32> {
        if arena.device != self {
            return Err(ERR_BAD_HANDLE);
        }
        let req = FluxFlashAttnF32V1 {
            arena_buffer: arena.buffer.0,
            q_offset: q_offset as u64,
            k_offset: k_offset as u64,
            v_offset: v_offset as u64,
            out_offset: out_offset as u64,
            heads,
            seq_len,
            scale_bits: scale.to_bits(),
            reserved: 0,
        };
        rc_result(unsafe { vcabi::trueos_cabi_vgpu_flux_flash_attn_f32_v1(self.0, &req) })
    }
    pub fn allocate_vvideo_mem(self, bytes: usize, usage: u32) -> Result<VVideoMem, i32> {
        if bytes == 0 {
            return Err(ERR_UNSUPPORTED);
        }
        let mapped_bytes = bytes
            .checked_add(VVIDEO_PAGE_BYTES - 1)
            .map(|value| value & !(VVIDEO_PAGE_BYTES - 1))
            .ok_or(ERR_OUT_OF_MEMORY)?;
        let layout = Layout::from_size_align(mapped_bytes, VVIDEO_PAGE_BYTES)
            .map_err(|_| ERR_OUT_OF_MEMORY)?;
        let ptr = NonNull::new(unsafe { alloc_zeroed(layout) }).ok_or(ERR_OUT_OF_MEMORY)?;
        let mut handle = 0u64;
        let rc = unsafe {
            vcabi::trueos_cabi_vgpu_vvideo_create(
                self.0,
                ptr.as_ptr() as u64,
                mapped_bytes,
                usage,
                &mut handle,
            )
        };
        if let Err(error) = rc_result(rc) {
            unsafe { dealloc(ptr.as_ptr(), layout) };
            return Err(error);
        }
        Ok(VVideoMem {
            device: self,
            buffer: Buffer(handle),
            ptr,
            requested_bytes: bytes,
            mapped_bytes,
            layout,
        })
    }

    pub fn create_queue(self, class: QueueClass) -> Result<Queue, i32> {
        let mut handle = 0u64;
        rc_result(unsafe {
            vcabi::trueos_cabi_vgpu_queue_create(self.0, class as u32, &mut handle)
        })?;
        Ok(Queue {
            device: self,
            handle,
        })
    }

    /// Import the current UI4 back-buffer write lease, acquired by the frame's
    /// GPU begin operation. Dropping an unused import cancels that write lease.
    /// Submit consumes only the import; the frame must still be published.
    pub fn acquire_ui4_surface(self, window_id: u32) -> Result<Ui4Surface, i32> {
        let mut info = SurfaceInfo::default();
        rc_result(unsafe {
            vcabi::trueos_cabi_vgpu_ui4_surface_acquire(self.0, window_id, &mut info)
        })?;
        if info.surface == 0
            || info.width == 0
            || info.height == 0
            || info.pitch < info.width.saturating_mul(4)
            || info.format != SURFACE_FORMAT_RGBA8_UNORM_SRGB
        {
            return Err(ERR_IO);
        }
        Ok(Ui4Surface {
            device: self,
            surface: Surface(info.surface),
            info,
            live: true,
        })
    }

    pub fn create_shader_module(self, package_digest: u64) -> Result<ShaderModule, i32> {
        let mut handle = 0;
        rc_result(unsafe {
            vcabi::trueos_cabi_vgpu_shader_module_create(self.0, package_digest, &mut handle)
        })?;
        (handle != 0).then_some(ShaderModule(handle)).ok_or(ERR_IO)
    }

    pub fn destroy_shader_module(self, shader: ShaderModule) -> Result<(), i32> {
        rc_result(unsafe { vcabi::trueos_cabi_vgpu_shader_module_destroy(self.0, shader.0) })
    }

    pub fn create_render_pipeline(
        self,
        shader: ShaderModule,
        vertex_stride: u32,
        position_offset: u32,
    ) -> Result<RenderPipeline, i32> {
        let mut handle = 0;
        rc_result(unsafe {
            vcabi::trueos_cabi_vgpu_render_pipeline_create(
                self.0,
                shader.0,
                vertex_stride,
                position_offset,
                &mut handle,
            )
        })?;
        (handle != 0)
            .then_some(RenderPipeline(handle))
            .ok_or(ERR_IO)
    }

    pub fn destroy_render_pipeline(self, pipeline: RenderPipeline) -> Result<(), i32> {
        rc_result(unsafe { vcabi::trueos_cabi_vgpu_render_pipeline_destroy(self.0, pipeline.0) })
    }

    pub fn buffer_info(self, buffer: Buffer) -> Result<BufferInfo, i32> {
        let mut info = BufferInfo::default();
        rc_result(unsafe { vcabi::trueos_cabi_vgpu_buffer_info(self.0, buffer.0, &mut info) })?;
        Ok(info)
    }

    pub fn write_buffer(self, buffer: Buffer, offset: usize, bytes: &[u8]) -> Result<usize, i32> {
        count_result(unsafe {
            vcabi::trueos_cabi_vgpu_buffer_write(
                self.0,
                buffer.0,
                offset,
                bytes.as_ptr(),
                bytes.len(),
            )
        })
    }

    pub fn read_buffer(self, buffer: Buffer, offset: usize, out: &mut [u8]) -> Result<usize, i32> {
        count_result(unsafe {
            vcabi::trueos_cabi_vgpu_buffer_read(
                self.0,
                buffer.0,
                offset,
                out.as_mut_ptr(),
                out.len(),
            )
        })
    }

    pub fn destroy_buffer(self, buffer: Buffer) -> Result<(), i32> {
        rc_result(unsafe { vcabi::trueos_cabi_vgpu_buffer_destroy(self.0, buffer.0) })
    }

    /// Render without a UI4 window. Output must be an ordinary MAP_READ |
    /// MAP_WRITE buffer of at least width * height * 4 bytes. On success all
    /// visible pixels are initialized and GPU retirement precedes CPU readback.
    pub fn submit_offscreen_indexed_batch_v1(
        self,
        queue: Queue,
        output: Buffer,
        width: u32,
        height: u32,
        pipeline: RenderPipeline,
        vertices: Buffer,
        indices: Buffer,
        mut batch: IndexedDrawBatchV2,
    ) -> Result<TimelinePoint, i32> {
        if queue.device != self {
            return Err(ERR_BAD_HANDLE);
        }
        batch.surface = 0;
        batch.pipeline = pipeline.0;
        batch.vertex_buffer = vertices.0;
        batch.index_buffer = indices.0;
        let request = OffscreenIndexedBatchV1 {
            output_buffer: output.0,
            width,
            height,
            batch,
        };
        let mut point = TimelinePoint::default();
        rc_result(unsafe {
            vcabi::trueos_cabi_vgpu_offscreen_indexed_batch_v1(
                self.0,
                queue.handle,
                &request,
                &mut point,
            )
        })?;
        Ok(point)
    }

    /// Render one textured triangle list into a private color and depth target.
    /// GPU retirement precedes readback. The output must be an ordinary
    /// MAP_READ | MAP_WRITE buffer of at least width * height * 4 bytes.
    pub fn submit_offscreen_indexed_draw_v1(
        self,
        queue: Queue,
        output: Buffer,
        extent: [u32; 2],
        pipeline: RenderPipeline,
        vertices: Buffer,
        indices: Buffer,
        mut draw: IndexedDraw,
    ) -> Result<TimelinePoint, i32> {
        if queue.device != self {
            return Err(ERR_BAD_HANDLE);
        }
        draw.surface = 0;
        draw.pipeline = pipeline.0;
        draw.vertex_buffer = vertices.0;
        draw.index_buffer = indices.0;
        let request = OffscreenIndexedDrawV1 {
            output_buffer: output.0,
            width: extent[0],
            height: extent[1],
            draw,
        };
        let mut point = TimelinePoint::default();
        rc_result(unsafe {
            vcabi::trueos_cabi_vgpu_offscreen_indexed_draw_v1(
                self.0, queue.handle, &request, &mut point,
            )
        })?;
        Ok(point)
    }

    pub fn submit_control_nop(self, queue: Queue) -> Result<TimelinePoint, i32> {
        if queue.device != self {
            return Err(ERR_BAD_HANDLE);
        }
        let mut point = TimelinePoint::default();
        rc_result(unsafe {
            vcabi::trueos_cabi_vgpu_submit_control_nop(self.0, queue.handle, &mut point)
        })?;
        Ok(point)
    }

    /// Submit one complete WebGPU render-pass clear to an imported UI4
    /// surface. The surface is consumed: successful retirement transfers its
    /// exact producer release back to UI4, while failure remains fail-closed.
    pub fn submit_ui4_clear(
        self,
        queue: Queue,
        surface: Ui4Surface,
        rgba8_srgb: u32,
    ) -> Result<TimelinePoint, i32> {
        if queue.device != self || surface.device != self {
            return Err(ERR_BAD_HANDLE);
        }
        let mut surface = surface;
        let mut point = TimelinePoint::default();
        rc_result(unsafe {
            vcabi::trueos_cabi_vgpu_ui4_surface_clear_submit(
                self.0,
                queue.handle,
                surface.surface.0,
                rgba8_srgb,
                &mut point,
            )
        })?;
        surface.live = false;
        Ok(point)
    }

    /// Retire one native graphics draw and stage its render fence in UI4.
    /// The caller must then publish the owning frame through its ordinary
    /// publisher; the compute-only publisher rejects native render fences.
    pub fn submit_ui4_indexed(
        self,
        queue: Queue,
        surface: Ui4Surface,
        pipeline: RenderPipeline,
        vertex_buffer: Buffer,
        index_buffer: Buffer,
        mut draw: IndexedDraw,
    ) -> Result<TimelinePoint, i32> {
        if queue.device != self || surface.device != self {
            return Err(ERR_BAD_HANDLE);
        }
        let mut surface = surface;
        draw.surface = surface.surface.0;
        draw.pipeline = pipeline.0;
        draw.vertex_buffer = vertex_buffer.0;
        draw.index_buffer = index_buffer.0;
        let mut point = TimelinePoint::default();
        rc_result(unsafe {
            vcabi::trueos_cabi_vgpu_ui4_indexed_submit(self.0, queue.handle, &draw, &mut point)
        })?;
        surface.live = false;
        Ok(point)
    }

    /// Register immutable Body Skin bind rows for an existing streaming window.
    /// A bind row is XYZ, destination index, two zero words, four joint
    /// indices and four weights. The two capacities are vertex and index counts.
    pub fn create_emomodel_live_skin(
        self,
        window: u32,
        bind: &[u8],
        joint_count: u32,
        vertex_capacity: usize,
        index_capacity: usize,
    ) -> Result<(), i32> {
        let bind_bytes = u32::try_from(bind.len()).map_err(|_| ERR_UNSUPPORTED)?;
        let vertex_capacity = u32::try_from(vertex_capacity).map_err(|_| ERR_UNSUPPORTED)?;
        let index_capacity = u32::try_from(index_capacity).map_err(|_| ERR_UNSUPPORTED)?;
        if bind.is_empty() || !bind.len().is_multiple_of(56) {
            return Err(ERR_UNSUPPORTED);
        }
        let staging = self.create_buffer(bind.len(), BUFFER_USAGE_MAP_READ | BUFFER_USAGE_MAP_WRITE)?;
        let create = (|| {
            if self.write_buffer(staging, 0, bind)? != bind.len() {
                return Err(ERR_IO);
            }
            rc_result(unsafe {
                vcabi::trueos_cabi_vgpu_emomodel_live_skin_create_v1(
                    self.0,
                    window,
                    staging.0,
                    bind_bytes,
                    joint_count,
                    vertex_capacity,
                    index_capacity,
                )
            })
        })();
        create.and(self.destroy_buffer(staging))
    }

    /// Submit the same indexed scene with optional GPU positions for the registered rows.
    pub fn submit_ui4_emomodel_live_skin(
        self,
        queue: Queue,
        mut surface: Ui4Surface,
        pipeline: RenderPipeline,
        vertex_buffer: Buffer,
        index_buffer: Buffer,
        mut draw: IndexedDraw,
        palette: &[u8],
        view_projection: &[f32; 16],
    ) -> Result<TimelinePoint, i32> {
        if queue.device != self || surface.device != self {
            return Err(ERR_BAD_HANDLE);
        }
        draw.surface = surface.surface.0;
        draw.pipeline = pipeline.0;
        draw.vertex_buffer = vertex_buffer.0;
        draw.index_buffer = index_buffer.0;
        let mut point = TimelinePoint::default();
        rc_result(unsafe {
            vcabi::trueos_cabi_vgpu_emomodel_live_skin_submit_v1(
                self.0,
                queue.handle,
                &draw,
                palette.as_ptr(),
                palette.len(),
                view_projection.as_ptr(),
                &mut point,
            )
        })?;
        surface.live = false;
        Ok(point)
    }

    /// Create a resident mesh for an owned UI4 window. The bind and index data
    /// are uploaded only during creation, through an ordinary broker buffer.
    pub fn create_emomodel_skin(
        self,
        window: u32,
        bind: &[u8],
        indices: &[u32],
        rgba: &[u8],
        width: u32,
        joint_count: u32,
    ) -> Result<(), i32> {
        let bind_bytes = u32::try_from(bind.len()).map_err(|_| ERR_UNSUPPORTED)?;
        let index_count = u32::try_from(indices.len()).map_err(|_| ERR_UNSUPPORTED)?;
        let index_bytes = size_of_val(indices);
        let total = bind
            .len()
            .checked_add(index_bytes)
            .and_then(|bytes| bytes.checked_add(rgba.len()))
            .ok_or(ERR_UNSUPPORTED)?;
        if bind.is_empty() || indices.is_empty() || rgba.len() != width as usize * 4 {
            return Err(ERR_UNSUPPORTED);
        }
        let staging = self.create_buffer(total, BUFFER_USAGE_MAP_READ | BUFFER_USAGE_MAP_WRITE)?;
        let index_data =
            unsafe { core::slice::from_raw_parts(indices.as_ptr().cast::<u8>(), index_bytes) };
        let result = (|| {
            for (offset, bytes) in [
                (0, bind),
                (bind.len(), index_data),
                (bind.len() + index_bytes, rgba),
            ] {
                if self.write_buffer(staging, offset, bytes)? != bytes.len() {
                    return Err(ERR_IO);
                }
            }
            rc_result(unsafe {
                vcabi::trueos_cabi_vgpu_emomodel_skin_create_v1(
                    self.0,
                    window,
                    staging.0,
                    bind_bytes,
                    index_count,
                    width,
                    joint_count,
                )
            })
        })();
        let cleanup = self.destroy_buffer(staging);
        result.and(cleanup)
    }

    /// Skin and draw through the GPU, then stage the ordinary UI4 render fence.
    pub fn submit_emomodel_skin(
        self,
        queue: Queue,
        mut surface: Ui4Surface,
        palette: &[u8],
        frame: &[f32; 24],
    ) -> Result<TimelinePoint, i32> {
        if queue.device != self || surface.device != self {
            return Err(ERR_BAD_HANDLE);
        }
        let mut point = TimelinePoint::default();
        rc_result(unsafe {
            vcabi::trueos_cabi_vgpu_emomodel_skin_submit_v1(
                self.0,
                queue.handle,
                surface.surface.0,
                palette.as_ptr(),
                palette.len(),
                frame.as_ptr(),
                &mut point,
            )
        })?;
        surface.live = false;
        Ok(point)
    }

    pub fn destroy_emomodel_skin(self, window: u32) -> Result<(), i32> {
        rc_result(unsafe { vcabi::trueos_cabi_vgpu_emomodel_skin_destroy_v1(self.0, window) })
    }

    pub fn submit_ui4_indexed_batch(
        self,
        queue: Queue,
        surface: Ui4Surface,
        pipeline: RenderPipeline,
        vertex_buffer: Buffer,
        index_buffer: Buffer,
        mut batch: IndexedDrawBatch,
    ) -> Result<TimelinePoint, i32> {
        if queue.device != self
            || surface.device != self
            || batch.draw_count == 0
            || batch.draw_count as usize > MAX_INDEXED_BATCH_DRAWS
        {
            return Err(ERR_BAD_HANDLE);
        }
        let mut surface = surface;
        batch.surface = surface.surface.0;
        batch.pipeline = pipeline.0;
        batch.vertex_buffer = vertex_buffer.0;
        batch.index_buffer = index_buffer.0;
        let mut point = TimelinePoint::default();
        rc_result(unsafe {
            vcabi::trueos_cabi_vgpu_ui4_indexed_batch_submit(
                self.0,
                queue.handle,
                &batch,
                &mut point,
            )
        })?;
        surface.live = false;
        Ok(point)
    }

    pub fn submit_ui4_indexed_batch_v2(
        self,
        queue: Queue,
        surface: Ui4Surface,
        pipeline: RenderPipeline,
        vertex_buffer: Buffer,
        index_buffer: Buffer,
        mut batch: IndexedDrawBatchV2,
    ) -> Result<TimelinePoint, i32> {
        if queue.device != self
            || surface.device != self
            || batch.draw_count == 0
            || batch.draw_count as usize > MAX_INDEXED_BATCH_V2_SUBMIT_DRAWS
        {
            return Err(ERR_BAD_HANDLE);
        }
        let mut surface = surface;
        batch.surface = surface.surface.0;
        batch.pipeline = pipeline.0;
        batch.vertex_buffer = vertex_buffer.0;
        batch.index_buffer = index_buffer.0;
        let mut point = TimelinePoint::default();
        rc_result(unsafe {
            vcabi::trueos_cabi_vgpu_ui4_indexed_batch_submit_v2(
                self.0,
                queue.handle,
                &batch,
                &mut point,
            )
        })?;
        surface.live = false;
        Ok(point)
    }

    /// Rasterize an ordered frame of CPU-prepared WC3 triangles onto one UI4
    /// surface. Vertex, state and index ranges share the two batch buffers.
    pub fn submit_ui4_prepared_raster_batch_v1(
        self,
        queue: Queue,
        surface: Ui4Surface,
        pipeline: RenderPipeline,
        vertex_buffer: Buffer,
        index_buffer: Buffer,
        mut batch: PreparedRasterBatchV1,
    ) -> Result<TimelinePoint, i32> {
        if queue.device != self
            || surface.device != self
            || batch.draw_count == 0
            || batch.draw_count as usize > MAX_PREPARED_RASTER_SUBMIT_DRAWS
        {
            return Err(ERR_BAD_HANDLE);
        }
        let mut surface = surface;
        batch.surface = surface.surface.0;
        batch.pipeline = pipeline.0;
        batch.vertex_buffer = vertex_buffer.0;
        batch.index_buffer = index_buffer.0;
        let mut point = TimelinePoint::default();
        rc_result(unsafe {
            vcabi::trueos_cabi_vgpu_ui4_prepared_raster_batch_v1(
                self.0,
                queue.handle,
                &batch,
                &mut point,
            )
        })?;
        surface.live = false;
        Ok(point)
    }

    pub fn create_retained_mesh(
        self,
        vertex_buffer: Buffer,
        index_buffer: Buffer,
        mut descriptor: RetainedMeshDescriptor,
    ) -> Result<RetainedMesh, i32> {
        descriptor.vertex_buffer = vertex_buffer.0;
        descriptor.index_buffer = index_buffer.0;
        let mut mesh = 0;
        rc_result(unsafe {
            vcabi::trueos_cabi_vgpu_retained_mesh_create(self.0, &descriptor, &mut mesh)
        })?;
        Ok(RetainedMesh(mesh))
    }

    pub fn destroy_retained_mesh(self, mesh: RetainedMesh) -> Result<(), i32> {
        rc_result(unsafe { vcabi::trueos_cabi_vgpu_retained_mesh_destroy(self.0, mesh.0) })
    }

    pub fn submit_retained_frame(
        self,
        queue: Queue,
        surface: Ui4Surface,
        mesh: RetainedMesh,
        static_vertex_buffer: Buffer,
        static_index_buffer: Buffer,
        mut submit: RetainedFrameSubmit,
    ) -> Result<TimelinePoint, i32> {
        if queue.device != self || surface.device != self {
            return Err(ERR_BAD_HANDLE);
        }
        let mut surface = surface;
        submit.surface = surface.surface.0;
        submit.mesh = mesh.0;
        submit.static_vertex_buffer = static_vertex_buffer.0;
        submit.static_index_buffer = static_index_buffer.0;
        let mut point = TimelinePoint::default();
        rc_result(unsafe {
            vcabi::trueos_cabi_vgpu_retained_frame_submit(self.0, queue.handle, &submit, &mut point)
        })?;
        surface.live = false;
        Ok(point)
    }

    pub fn submit_retained_frame_v2(
        self,
        queue: Queue,
        surface: Ui4Surface,
        mesh: RetainedMesh,
        static_vertex_buffer: Buffer,
        static_index_buffer: Buffer,
        mut submit: RetainedFrameSubmitV2,
    ) -> Result<TimelinePoint, i32> {
        if queue.device != self || surface.device != self {
            return Err(ERR_BAD_HANDLE);
        }
        let mut surface = surface;
        submit.frame.surface = surface.surface.0;
        submit.frame.mesh = mesh.0;
        submit.frame.static_vertex_buffer = static_vertex_buffer.0;
        submit.frame.static_index_buffer = static_index_buffer.0;
        let mut point = TimelinePoint::default();
        rc_result(unsafe {
            vcabi::trueos_cabi_vgpu_retained_frame_submit_v2(
                self.0,
                queue.handle,
                &submit,
                &mut point,
            )
        })?;
        surface.live = false;
        Ok(point)
    }

    /// One render pass, up to four unlit textures, with persistent geometry.
    pub fn submit_retained_textured_frame_v1(
        self,
        queue: Queue,
        surface: Ui4Surface,
        mesh: RetainedMesh,
        mut submit: RetainedTexturedFrameV1,
    ) -> Result<TimelinePoint, i32> {
        if queue.device != self || surface.device != self {
            return Err(ERR_BAD_HANDLE);
        }
        let mut surface = surface;
        submit.frame.surface = surface.surface.0;
        submit.frame.mesh = mesh.0;
        let mut point = TimelinePoint::default();
        rc_result(unsafe {
            vcabi::trueos_cabi_vgpu_retained_textured_frame_v1(
                self.0,
                queue.handle,
                &submit,
                &mut point,
            )
        })?;
        surface.live = false;
        Ok(point)
    }

    pub fn submit_retained_frame_v3(
        self,
        queue: Queue,
        surface: Ui4Surface,
        mesh: RetainedMesh,
        static_vertex_buffer: Buffer,
        static_index_buffer: Buffer,
        mut submit: RetainedFrameSubmitV3,
    ) -> Result<TimelinePoint, i32> {
        if queue.device != self || surface.device != self {
            return Err(ERR_BAD_HANDLE);
        }
        let mut surface = surface;
        submit.frame.frame.surface = surface.surface.0;
        submit.frame.frame.mesh = mesh.0;
        submit.frame.frame.static_vertex_buffer = static_vertex_buffer.0;
        submit.frame.frame.static_index_buffer = static_index_buffer.0;
        let mut point = TimelinePoint::default();
        rc_result(unsafe {
            vcabi::trueos_cabi_vgpu_retained_frame_submit_v3(
                self.0,
                queue.handle,
                &submit,
                &mut point,
            )
        })?;
        surface.live = false;
        Ok(point)
    }

    pub fn submit_retained_frame_v4(
        self,
        queue: Queue,
        surface: Ui4Surface,
        mesh: RetainedMesh,
        cube_mesh: RetainedMesh,
        static_vertex_buffer: Buffer,
        static_index_buffer: Buffer,
        mut submit: RetainedFrameSubmitV4,
    ) -> Result<TimelinePoint, i32> {
        if queue.device != self || surface.device != self {
            return Err(ERR_BAD_HANDLE);
        }
        let mut surface = surface;
        submit.frame.frame.surface = surface.surface.0;
        submit.frame.frame.mesh = mesh.0;
        submit.cubes.mesh = cube_mesh.0;
        submit.frame.frame.static_vertex_buffer = static_vertex_buffer.0;
        submit.frame.frame.static_index_buffer = static_index_buffer.0;
        let mut point = TimelinePoint::default();
        rc_result(unsafe {
            vcabi::trueos_cabi_vgpu_retained_frame_submit_v4(
                self.0,
                queue.handle,
                &submit,
                &mut point,
            )
        })?;
        surface.live = false;
        Ok(point)
    }

    pub fn timeline(self, queue: Queue) -> Result<TimelineStatus, i32> {
        if queue.device != self {
            return Err(ERR_BAD_HANDLE);
        }
        let mut status = TimelineStatus::default();
        rc_result(unsafe { vcabi::trueos_cabi_vgpu_timeline(self.0, queue.handle, &mut status) })?;
        Ok(status)
    }

    pub fn wait(self, queue: Queue, value: u64) -> Result<(), i32> {
        if queue.device != self {
            return Err(ERR_BAD_HANDLE);
        }
        rc_result(unsafe { vcabi::trueos_cabi_vgpu_wait(self.0, queue.handle, value) })
    }

    pub fn destroy_queue(self, queue: Queue) -> Result<(), i32> {
        if queue.device != self {
            return Err(ERR_BAD_HANDLE);
        }
        rc_result(unsafe { vcabi::trueos_cabi_vgpu_queue_destroy(self.0, queue.handle) })
    }

    pub fn close(self) -> Result<(), i32> {
        rc_result(unsafe { vcabi::trueos_cabi_vgpu_close(self.0) })
    }
}

impl Buffer {
    pub const fn raw(self) -> u64 {
        self.0
    }
}

#[derive(Debug)]
pub struct Ui4Surface {
    device: Device,
    surface: Surface,
    info: SurfaceInfo,
    live: bool,
}

impl Ui4Surface {
    pub const fn info(&self) -> SurfaceInfo {
        self.info
    }

    pub const fn surface(&self) -> Surface {
        self.surface
    }

    pub fn discard(mut self) -> Result<(), i32> {
        let result = rc_result(unsafe {
            vcabi::trueos_cabi_vgpu_ui4_surface_discard(self.device.0, self.surface.0)
        });
        if result.is_ok() {
            self.live = false;
        }
        result
    }
}

impl Drop for Ui4Surface {
    fn drop(&mut self) {
        if self.live {
            let rc = unsafe {
                vcabi::trueos_cabi_vgpu_ui4_surface_discard(self.device.0, self.surface.0)
            };
            if rc == 0 {
                self.live = false;
            }
        }
    }
}

impl VVideoMem {
    pub const fn len(&self) -> usize {
        self.requested_bytes
    }

    /// Page-rounded extent registered in the VM's PPGTT.
    pub const fn mapped_len(&self) -> usize {
        self.mapped_bytes
    }

    pub const fn is_empty(&self) -> bool {
        self.requested_bytes == 0
    }

    pub const fn buffer(&self) -> Buffer {
        self.buffer
    }

    pub const fn as_ptr(&self) -> *const u8 {
        self.ptr.as_ptr()
    }

    pub fn as_bytes(&mut self) -> &[u8] {
        unsafe { core::slice::from_raw_parts(self.ptr.as_ptr(), self.requested_bytes) }
    }

    pub fn as_bytes_mut(&mut self) -> &mut [u8] {
        unsafe { core::slice::from_raw_parts_mut(self.ptr.as_ptr(), self.requested_bytes) }
    }

    pub fn as_slice<T: VVideoPod>(&mut self) -> Result<&[T], i32> {
        if core::mem::size_of::<T>() == 0
            || self.requested_bytes % core::mem::size_of::<T>() != 0
            || !(self.ptr.as_ptr() as usize).is_multiple_of(core::mem::align_of::<T>())
        {
            return Err(ERR_UNSUPPORTED);
        }
        Ok(unsafe {
            core::slice::from_raw_parts(
                self.ptr.as_ptr() as *const T,
                self.requested_bytes / core::mem::size_of::<T>(),
            )
        })
    }

    pub fn as_slice_mut<T: VVideoPod>(&mut self) -> Result<&mut [T], i32> {
        if core::mem::size_of::<T>() == 0
            || self.requested_bytes % core::mem::size_of::<T>() != 0
            || !(self.ptr.as_ptr() as usize).is_multiple_of(core::mem::align_of::<T>())
        {
            return Err(ERR_UNSUPPORTED);
        }
        Ok(unsafe {
            core::slice::from_raw_parts_mut(
                self.ptr.as_ptr() as *mut T,
                self.requested_bytes / core::mem::size_of::<T>(),
            )
        })
    }

    pub fn slice(&self, offset: usize, bytes: usize) -> Result<BufferSlice, i32> {
        let end = offset.checked_add(bytes).ok_or(ERR_UNSUPPORTED)?;
        if end > self.requested_bytes {
            return Err(ERR_UNSUPPORTED);
        }
        Ok(BufferSlice {
            buffer: self.buffer.0,
            offset: offset as u64,
            bytes: bytes as u64,
        })
    }

    pub fn flush(&self, offset: usize, bytes: usize) -> Result<(), i32> {
        rc_result(unsafe {
            vcabi::trueos_cabi_vgpu_vvideo_flush(self.device.0, self.buffer.0, offset, bytes)
        })
    }

    pub fn invalidate(&self, offset: usize, bytes: usize) -> Result<(), i32> {
        rc_result(unsafe {
            vcabi::trueos_cabi_vgpu_vvideo_invalidate(self.device.0, self.buffer.0, offset, bytes)
        })
    }
}

impl Drop for VVideoMem {
    fn drop(&mut self) {
        let rc = unsafe { vcabi::trueos_cabi_vgpu_buffer_destroy(self.device.0, self.buffer.0) };
        if rc == 0 {
            unsafe { dealloc(self.ptr.as_ptr(), self.layout) };
        }
        // On an unexpected busy/device failure, intentionally leak the guest
        // allocation rather than let its physical pages be reused while a GPU
        // mapping might still exist.
    }
}

impl Queue {
    pub const fn raw(self) -> u64 {
        self.handle
    }
}

fn rc_result(rc: i32) -> Result<(), i32> {
    if rc == 0 { Ok(()) } else { Err(rc) }
}

fn count_result(count: isize) -> Result<usize, i32> {
    if count < 0 {
        Err(count as i32)
    } else {
        Ok(count as usize)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_capabilities_form_the_stable_control_waist() {
        assert!(Capabilities::DEFAULT.contains(Capabilities::BUFFER));
        assert!(Capabilities::DEFAULT.contains(Capabilities::QUEUE));
        assert!(Capabilities::DEFAULT.contains(Capabilities::TIMELINE));
        assert!(!Capabilities::DEFAULT.contains(Capabilities::PRESENT));
    }

    #[test]
    fn device_info_reports_adjacency_rendering_as_an_explicit_feature() {
        assert!(!DeviceInfo::default().supports_adjacency_topology_rendering());
        let info = DeviceInfo {
            flags: DeviceInfo::FLAG_ADJACENCY_TOPOLOGY_RENDERING,
            ..DeviceInfo::default()
        };
        assert!(info.supports_adjacency_topology_rendering());
        assert!(!info.is_lost());
    }

    #[test]
    fn indexed_msaa_is_an_explicit_standalone_draw() {
        assert!(indexed_draw_flags_valid(IndexedDraw::default().texture_reserved));
        assert!(!indexed_draw_flags_valid(INDEXED_DRAW_MSAA2 | INDEXED_DRAW_MSAA4));
        for flag in [INDEXED_DRAW_MSAA2, INDEXED_DRAW_MSAA4] {
            assert!(indexed_draw_flags_valid(flag));
            for incompatible in [
                INDEXED_DRAW_LOAD_COLOR,
                INDEXED_DRAW_DRAWABLE_DEPTH,
                INDEXED_DRAW_DEPTH_TEST,
                INDEXED_DRAW_DEPTH_WRITE,
                INDEXED_DRAW_CLEAR_DEPTH,
                INDEXED_DRAW_GEOMETRY_CLEAR,
                INDEXED_DRAW_DEPTH_COMPARE_MASK,
                1 << 31,
            ] {
                assert!(!indexed_draw_flags_valid(flag | incompatible));
            }
        }
    }

    #[test]
    fn indexed_stream_resources_accepts_only_standalone_sample_modes() {
        assert!(!DeviceInfo::default().supports_indexed_stream_resources());
        assert!(
            DeviceInfo {
                flags: DeviceInfo::FLAG_INDEXED_STREAM_RESOURCES,
                ..DeviceInfo::default()
            }
            .supports_indexed_stream_resources()
        );
        let flag = INDEXED_DRAW_STREAM_RESOURCES;
        assert!(indexed_draw_flags_valid(flag));
        assert!(indexed_draw_flags_valid(flag | INDEXED_DRAW_MSAA2));
        assert!(indexed_draw_flags_valid(flag | INDEXED_DRAW_MSAA4));
        assert!(!indexed_draw_flags_valid(
            flag | INDEXED_DRAW_MSAA2 | INDEXED_DRAW_MSAA4
        ));
        assert!(!indexed_draw_flags_valid(flag | INDEXED_DRAW_LOAD_COLOR));
        assert!(!indexed_draw_flags_valid(flag | INDEXED_DRAW_DRAWABLE_DEPTH));
        assert!(!indexed_draw_flags_valid(flag | INDEXED_DRAW_GEOMETRY_CLEAR));
    }

    #[test]
    fn indexed_msaa_support_is_reported_and_bounded() {
        assert!(!DeviceInfo::default().supports_indexed_msaa2());
        assert!(!DeviceInfo::default().supports_indexed_msaa4());
        let only_two = DeviceInfo {
            flags: DeviceInfo::FLAG_INDEXED_MSAA2,
            ..DeviceInfo::default()
        };
        let only_four = DeviceInfo {
            flags: DeviceInfo::FLAG_INDEXED_MSAA4,
            ..DeviceInfo::default()
        };
        assert!(only_two.supports_indexed_msaa2());
        assert!(!only_two.supports_indexed_msaa4());
        assert!(only_four.supports_indexed_msaa4());
        assert!(!only_four.supports_indexed_msaa2());
        assert!(indexed_msaa_extent_supported(640, 560));
        assert!(indexed_msaa_extent_supported(1280, 720));
        for [width, height] in [[1280, 1440], [2560, 720], [1920, 1080], [2560, 1440]] {
            assert!(indexed_msaa_extent_supported(width, height));
            assert!(indexed_msaa4_extent_supported(width, height));
        }
        for [width, height] in [
            [0, 560],
            [640, 0],
            [2561, 1440],
            [2560, 1441],
            [2561, 1],
            [1, 1441],
            [u32::MAX, u32::MAX],
        ] {
            assert!(!indexed_msaa_extent_supported(width, height));
            assert!(!indexed_msaa4_extent_supported(width, height));
        }
    }

    #[test]
    fn abi_records_have_stable_sizes() {
        assert_eq!(core::mem::size_of::<DeviceInfo>(), 48);
        assert_eq!(core::mem::size_of::<DeviceDiagnostics>(), 32);
        assert_eq!(core::mem::size_of::<BufferInfo>(), 16);
        assert_eq!(core::mem::size_of::<BufferSlice>(), 24);
        assert_eq!(core::mem::size_of::<SurfaceInfo>(), 32);
        assert_eq!(core::mem::size_of::<IndexedDraw>(), 104);
        assert_eq!(core::mem::offset_of!(IndexedDraw, texture_reserved), 96);
        assert_eq!(core::mem::size_of::<IndexedBatchDraw>(), 16);
        assert_eq!(core::mem::size_of::<IndexedDrawBatch>(), 312);
        assert_eq!(core::mem::size_of::<IndexedBatchDrawV2>(), 24);
        assert_eq!(core::mem::size_of::<IndexedDrawBatchV2>(), 14456);
        assert_eq!(core::mem::size_of::<RetainedMeshDescriptor>(), 48);
        assert_eq!(core::mem::offset_of!(RetainedMeshDescriptor, topology), 44);
        assert_eq!(core::mem::size_of::<RetainedTransformSeed>(), 64);
        assert_eq!(core::mem::size_of::<RetainedCamera>(), 368);
        assert_eq!(core::mem::size_of::<RetainedMaterial>(), 56);
        assert_eq!(core::mem::size_of::<RetainedFrameSubmit>(), 816);
        assert_eq!(core::mem::align_of::<RetainedFrameSubmit>(), 8);
        assert_eq!(core::mem::offset_of!(RetainedFrameSubmit, material), 16);
        assert_eq!(core::mem::offset_of!(RetainedFrameSubmit, static_vertex_revision), 116);
        assert_eq!(core::mem::offset_of!(RetainedFrameSubmit, camera), 120);
        assert_eq!(core::mem::offset_of!(RetainedFrameSubmit, seeds), 488);
        assert_eq!(core::mem::size_of::<RetainedMaterialParameters>(), 64);
        assert_eq!(core::mem::offset_of!(RetainedMaterialParameters, normal_scale), 28);
        assert_eq!(core::mem::offset_of!(RetainedMaterialParameters, flags), 48);
        assert_eq!(core::mem::size_of::<RetainedFrameSubmitV2>(), 880);
        assert_eq!(core::mem::offset_of!(RetainedFrameSubmitV2, frame), 0);
        assert_eq!(core::mem::offset_of!(RetainedFrameSubmitV2, material_parameters), 816);
        assert_eq!(core::mem::size_of::<RetainedCubeDraw>(), 32);
        assert_eq!(core::mem::size_of::<RetainedFrameSubmitV4>(), 912);
        assert_eq!(core::mem::offset_of!(RetainedFrameSubmitV4, cubes), 880);
        assert_eq!(core::mem::size_of::<TimelinePoint>(), 16);
        assert_eq!(core::mem::size_of::<TimelineStatus>(), 32);
    }

    #[test]
    fn vvideo_ownership_wrapper_is_send_and_sync() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<VVideoMem>();
    }
}

/// Fixed GL draw package: 96 vec4 state prefix, followed by pos/normal/color/UV vec4 vertices.
/// State layout is documented in tools/wc3-fixed-bake/README.md. Vertex offset is 1536.
pub const SHADER_PACKAGE_WC3_FIXED_FNV1A64: u64 = 0x68A95DFFA50DBC0F;
pub const WC3_FIXED_STATE_FLOATS: usize = 384;
pub const WC3_FIXED_STATE_BYTES: usize = 1536;
