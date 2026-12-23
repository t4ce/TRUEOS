//! GPU submission contract for TRUEOS `vlayer` / `vgpu` (Gen12 Xe-LP).
//!
//! Memory & coherency rules for the TRUEOS `SparsePpgtt` + `IntelPhysicalGpuDevice` path:
//! 1. Map the `Shingle` slab with `map_gpuvm` (**PAT0/WB**) so CPU writes stay hot in LLC.
//! 2. Map the scanout target with `map_gpuvm_scanout` (**PAT3/UC**).
//! 3. Emit a `PIPE_CONTROL` with RO/Texture cache invalidate before `3DPRIMITIVE` so
//!    Gen12 GT L3 pulls fresh 64-byte shingle lines straight from shared LLC.

use crate::scene::{Scene, Shingle};

/// Embedded WGSL source for offline compilation into TRUEOS's Gen12 shader package.
pub const SHINGLE_WGSL: &str = include_str!("../shaders/shingle.wgsl");

/// Gen12 PPGTT PAT contract constants matching `ppgtt.rs`.
pub const PAT_SLAB_WB: u8 = 0;
pub const PAT_SCANOUT_UC: u8 = 3;

/// Per-frame push-constant payload (80 bytes — fits within Gen12's 96-byte VS window).
#[repr(C)]
#[derive(Copy, Clone, Debug)]
pub struct FramePush {
    /// Column-major 4x4 projection matrix (flat ortho today, 3D camera tomorrow).
    pub view_proj: [[f32; 4]; 4],
    /// Render target size in pixels.
    pub viewport: [f32; 2],
    /// Monotonic time in seconds.
    pub time_sec: f32,
    /// Number of active shingles submitted to `draw_instanced(6, shingle_count)`.
    pub shingle_count: u32,
}

const _: () = assert!(core::mem::size_of::<FramePush>() == 80);
const _: () = assert!(core::mem::size_of::<FramePush>() <= 96);

impl FramePush {
    /// Pixel-exact orthographic projection:
    /// `(0..width, 0..height, 0..1)` -> NDC `(-1..1, +1..-1, 0..1)`.
    pub fn ortho(width: f32, height: f32, time_sec: f32, shingle_count: u32) -> Self {
        let w = if width > 0.0 { width } else { 1.0 };
        let h = if height > 0.0 { height } else { 1.0 };
        // Column-major matrix matching WGSL mat4x4<f32>.
        let view_proj = [
            [2.0 / w, 0.0, 0.0, 0.0],
            [0.0, -2.0 / h, 0.0, 0.0],
            [0.0, 0.0, 1.0, 0.0],
            [-1.0, 1.0, 0.0, 1.0],
        ];
        Self {
            view_proj,
            viewport: [w, h],
            time_sec,
            shingle_count,
        }
    }

    /// Raw byte view for writing directly into the VS push-constant buffer.
    #[inline]
    pub fn as_bytes(&self) -> &[u8] {
        unsafe {
            core::slice::from_raw_parts(
                (self as *const Self) as *const u8,
                core::mem::size_of::<Self>(),
            )
        }
    }
}

/// Complete single-draw submission packet handed to TRUEOS `vlayer` / `vgpu`.
#[derive(Copy, Clone, Debug)]
pub struct ShingleBatch<'a> {
    /// Contiguous slice of 64-byte shingles (typically backed by PAT0/WB DDR5).
    pub shingles: &'a [Shingle],
    /// Always 6 vertices (2 procedural triangles per instance, zero vertex buffer).
    pub vertex_count: u32,
    /// Number of shingle instances to draw.
    pub instance_count: u32,
    /// 80-byte VS push constants.
    pub push: FramePush,
    /// Hint to the RCS command builder to emit `PIPE_CONTROL` RO cache invalidate.
    pub invalidate_gt_l3: bool,
}

impl<'a> ShingleBatch<'a> {
    /// Build a single instanced draw batch directly from a `Scene`.
    #[inline]
    pub fn from_scene(scene: &'a Scene<'_>, width: f32, height: f32, time_sec: f32) -> Self {
        let count = scene.active_count();
        Self {
            shingles: scene.as_slice(),
            vertex_count: 6,
            instance_count: count,
            push: FramePush::ortho(width, height, time_sec, count),
            invalidate_gt_l3: true,
        }
    }

    /// Raw pointer to the first shingle for zero-copy GPUVA verification.
    #[inline]
    pub fn slab_ptr(&self) -> *const Shingle {
        self.shingles.as_ptr()
    }

    /// Active byte size of the slab.
    #[inline]
    pub fn slab_bytes(&self) -> usize {
        self.shingles.len() * core::mem::size_of::<Shingle>()
    }
}

/// Minimal 1-method bridge implemented by TRUEOS `vlayer` / `vgpu`.
///
/// The vgpu implementation only needs to:
/// 1. Bind the PAT0/WB shingle slab GPUVA at binding 0,
/// 2. Upload `batch.push.as_bytes()` into the 80B VS push-constant slot,
/// 3. Emit `PIPE_CONTROL` (GT L3 RO invalidate) when `batch.invalidate_gt_l3`,
/// 4. Kick one `3DPRIMITIVE` (`vertex_count = 6`, `instance_count = batch.instance_count`).
pub trait VgpuSink {
    fn submit_shingles(&mut self, batch: &ShingleBatch<'_>) -> Result<(), &'static str>;
}

/// Convenience null sink for headless tests or bring-up validation.
#[derive(Default, Debug)]
pub struct NullVgpuSink {
    pub submissions: u64,
    pub last_instances: u32,
}

impl VgpuSink for NullVgpuSink {
    fn submit_shingles(&mut self, batch: &ShingleBatch<'_>) -> Result<(), &'static str> {
        self.submissions += 1;
        self.last_instances = batch.instance_count;
        Ok(())
    }
}
