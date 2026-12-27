//! GPU submission contract for TRUEOS `vlayer` / `vgpu` (Gen12 Xe-LP).
//!
//! Submission contract for the TRUEOS vGPU -> Render0 -> UI4 path.
//!
//! The Blueprint owns a two-generation DMA buffer containing both shingle
//! generations plus one 80-byte frame record. The vGPU broker imports that
//! allocation into Render0's PPGTT, validates the descriptor and buffer
//! ownership, and emits one non-indexed draw with no vertex or index buffer.

use crate::atlas::AtlasLayout;
use crate::scene::{Scene, Shingle};

/// Embedded WGSL source for offline compilation into TRUEOS's Gen12 shader package.
pub const SHINGLE_WGSL: &str = include_str!("../shaders/shingle.wgsl");

/// FNV-1a 64-bit digest used by TRUEOS shader-package trust and evidence.
pub const fn fnv1a64(bytes: &[u8]) -> u64 {
    let mut digest = 0xcbf2_9ce4_8422_2325u64;
    let mut i = 0;
    while i < bytes.len() {
        digest ^= bytes[i] as u64;
        digest = digest.wrapping_mul(0x0000_0100_0000_01b3);
        i += 1;
    }
    digest
}

/// Pinned digest of the exact WGSL source that the offline bake must consume.
pub const SHINGLE_WGSL_FNV1A64: u64 = fnv1a64(SHINGLE_WGSL.as_bytes());

/// V2 shader source with the linear RGBA8 page-atlas sampling path.
pub const SHINGLE_V2_WGSL: &str = include_str!("../shaders/shingle_v2.wgsl");

/// Pinned digest of the exact V2 WGSL source the offline bake must consume.
pub const SHINGLE_V2_WGSL_FNV1A64: u64 = fnv1a64(SHINGLE_V2_WGSL.as_bytes());

/// Gen12 PPGTT PAT contract constants matching `ppgtt.rs`.
pub const PAT_SLAB_WB: u8 = 0;
pub const PAT_SCANOUT_UC: u8 = 3;
pub const SHINGLE_ABI_STRIDE_BYTES: usize = 64;

/// Per-frame projection/time payload (80 bytes). The baked shader reads this
/// from storage binding 1 because Render0 has no general VS push-constant path.
#[repr(C)]
#[derive(Copy, Clone, Debug)]
pub struct FramePush {
    /// Column-major 4x4 projection matrix (flat ortho today, 3D camera tomorrow).
    pub view_proj: [[f32; 4]; 4],
    /// Render target size in pixels.
    pub viewport: [f32; 2],
    /// Monotonic time in seconds.
    pub time_sec: f32,
    /// Number of active shingles; Render0 draws `6 * shingle_count` vertices.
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

    /// Reject non-finite projection/time data and zero-area viewports before
    /// the descriptor can cross into the trusted kernel broker.
    pub fn is_finite(&self) -> bool {
        self.view_proj
            .iter()
            .flatten()
            .all(|value| value.is_finite())
            && self.viewport.iter().all(|value| value.is_finite())
            && self.viewport[0] > 0.0
            && self.viewport[1] > 0.0
            && self.time_sec.is_finite()
    }

    /// Raw byte view for copying into the owner-mapped frame storage block.
    #[inline]
    pub fn as_bytes(&self) -> &[u8] {
        // SAFETY: `FramePush` is `#[repr(C)]` of four `f32`/`u32` arrays and
        // scalars totaling 80 bytes with no implicit padding, so all bytes of
        // `self` are initialized and valid to read as `&[u8]`.
        unsafe {
            core::slice::from_raw_parts(
                (self as *const Self) as *const u8,
                core::mem::size_of::<Self>(),
            )
        }
    }
}

/// 96-byte frame state for the V2 shader with an optional linear RGBA8 atlas.
#[repr(C)]
#[derive(Copy, Clone, Debug)]
pub struct FramePushV2 {
    pub view_proj: [[f32; 4]; 4],
    pub viewport: [f32; 2],
    pub time_sec: f32,
    pub shingle_count: u32,
    pub atlas_page_width: u32,
    pub atlas_page_height: u32,
    pub atlas_page_count: u32,
    pub atlas_flags: u32,
}

const _: () = assert!(core::mem::size_of::<FramePushV2>() == 96);

impl FramePushV2 {
    /// Pixel-exact orthographic projection with atlas dimensions.
    pub fn ortho(
        width: f32,
        height: f32,
        time_sec: f32,
        shingle_count: u32,
        atlas: AtlasLayout,
    ) -> Self {
        let w = if width > 0.0 { width } else { 1.0 };
        let h = if height > 0.0 { height } else { 1.0 };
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
            atlas_page_width: atlas.page_width,
            atlas_page_height: atlas.page_height,
            atlas_page_count: atlas.page_count,
            atlas_flags: 0,
        }
    }

    pub fn is_finite(&self) -> bool {
        self.view_proj
            .iter()
            .flatten()
            .all(|value| value.is_finite())
            && self.viewport.iter().all(|value| value.is_finite())
            && self.viewport[0] > 0.0
            && self.viewport[1] > 0.0
            && self.time_sec.is_finite()
    }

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

/// One fail-closed, owner-scoped submission across the Blueprint vGPU grant.
///
/// The slab generation remains in owner-mapped PPGTT memory. No shingle bytes
/// are copied by this descriptor; only the selected generation, bounds, and
/// 80-byte vertex-shader push value cross the boundary.
#[repr(C)]
#[derive(Copy, Clone, Debug)]
pub struct ShingleFloorSubmitV1 {
    pub shader_package_digest: u64,
    pub slab_generation: u8,
    pub reserved: [u8; 7],
    pub slab_byte_offset: u64,
    pub slab_byte_length: u64,
    pub active_count: u32,
    pub capacity: u32,
    pub push: FramePush,
}

// FramePush contains f32, so this wire value deliberately is not Eq/PartialEq.
const _: () = assert!(core::mem::size_of::<ShingleFloorSubmitV1>() == 120);
const _: () = assert!((core::mem::align_of::<ShingleFloorSubmitV1>() & 7) == 0);

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum ShingleSubmitError {
    UntrustedShaderPackage,
    InvalidSlabGeneration,
    ReservedBits,
    UnalignedSlabOffset,
    UnalignedAtlasOffset,
    SlabTooSmall,
    ActiveExceedsCapacity,
    NonFinitePushConstants,
    CountMismatch,
    AtlasUnusedMismatch,
    AtlasPageGeometry,
    AtlasByteRange,
}

impl ShingleFloorSubmitV1 {
    /// Validate in both the Blueprint wrapper and the kernel broker. Success on
    /// one side never substitutes for validation on the other.
    pub fn validate(&self, admitted_digest: u64) -> Result<(), ShingleSubmitError> {
        if self.shader_package_digest != admitted_digest {
            return Err(ShingleSubmitError::UntrustedShaderPackage);
        }
        if self.slab_generation > 1 {
            return Err(ShingleSubmitError::InvalidSlabGeneration);
        }
        if self.reserved != [0; 7] {
            return Err(ShingleSubmitError::ReservedBits);
        }
        if self.slab_byte_offset & 63 != 0 {
            return Err(ShingleSubmitError::UnalignedSlabOffset);
        }
        if self.capacity == 0 || self.active_count > self.capacity {
            return Err(ShingleSubmitError::ActiveExceedsCapacity);
        }
        if self.push.shingle_count != self.active_count {
            return Err(ShingleSubmitError::CountMismatch);
        }
        let needed_bytes = u64::from(self.capacity)
            .checked_mul(SHINGLE_ABI_STRIDE_BYTES as u64)
            .ok_or(ShingleSubmitError::SlabTooSmall)?;
        if self.slab_byte_length < needed_bytes {
            return Err(ShingleSubmitError::SlabTooSmall);
        }
        if !self.push.is_finite() {
            return Err(ShingleSubmitError::NonFinitePushConstants);
        }
        Ok(())
    }
}

/// Fail-closed V2 submission carrying an optional linear RGBA8 page atlas.
#[repr(C)]
#[derive(Copy, Clone, Debug)]
pub struct ShingleFloorSubmitV2 {
    pub shader_package_digest: u64,
    pub slab_generation: u8,
    pub reserved: [u8; 7],
    pub slab_byte_offset: u64,
    pub slab_byte_length: u64,
    pub active_count: u32,
    pub capacity: u32,
    pub atlas_byte_offset: u64,
    pub atlas_byte_length: u64,
    pub push: FramePushV2,
}

const _: () = assert!(core::mem::size_of::<ShingleFloorSubmitV2>() == 152);
const _: () = assert!((core::mem::align_of::<ShingleFloorSubmitV2>() & 7) == 0);

impl ShingleFloorSubmitV2 {
    pub fn validate(&self, admitted_digest: u64) -> Result<(), ShingleSubmitError> {
        if self.shader_package_digest != admitted_digest {
            return Err(ShingleSubmitError::UntrustedShaderPackage);
        }
        if self.slab_generation > 1 {
            return Err(ShingleSubmitError::InvalidSlabGeneration);
        }
        if self.reserved != [0; 7] {
            return Err(ShingleSubmitError::ReservedBits);
        }
        if self.slab_byte_offset & 63 != 0 {
            return Err(ShingleSubmitError::UnalignedSlabOffset);
        }
        if self.capacity == 0 || self.active_count > self.capacity {
            return Err(ShingleSubmitError::ActiveExceedsCapacity);
        }
        if self.push.shingle_count != self.active_count {
            return Err(ShingleSubmitError::CountMismatch);
        }
        let needed_slab = u64::from(self.capacity)
            .checked_mul(SHINGLE_ABI_STRIDE_BYTES as u64)
            .ok_or(ShingleSubmitError::SlabTooSmall)?;
        if self.slab_byte_length < needed_slab {
            return Err(ShingleSubmitError::SlabTooSmall);
        }
        if !self.push.is_finite() {
            return Err(ShingleSubmitError::NonFinitePushConstants);
        }

        if self.push.atlas_page_count == 0 {
            if self.push.atlas_page_width != 0
                || self.push.atlas_page_height != 0
                || self.push.atlas_flags != 0
                || self.atlas_byte_offset != 0
                || self.atlas_byte_length != 0
            {
                return Err(ShingleSubmitError::AtlasUnusedMismatch);
            }
            return Ok(());
        }

        if self.push.atlas_page_width == 0
            || self.push.atlas_page_height == 0
            || self.push.atlas_flags != 0
        {
            return Err(ShingleSubmitError::AtlasPageGeometry);
        }
        if self.atlas_byte_offset & 63 != 0 {
            return Err(ShingleSubmitError::UnalignedAtlasOffset);
        }
        let needed_atlas = u64::from(self.push.atlas_page_width)
            .checked_mul(u64::from(self.push.atlas_page_height))
            .and_then(|texels| texels.checked_mul(u64::from(self.push.atlas_page_count)))
            .and_then(|texels| texels.checked_mul(4))
            .ok_or(ShingleSubmitError::AtlasByteRange)?;
        if self.atlas_byte_length < needed_atlas {
            return Err(ShingleSubmitError::AtlasByteRange);
        }
        Ok(())
    }
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct ShingleSubmissionReceipt {
    pub timeline_point: u64,
    pub render_release: u64,
}

/// Realm-independent submission bridge. TRUEOS-V implements this over its
/// owner-scoped vGPU device; headless tests implement it without a kernel.
pub trait ShingleSink {
    fn submit_shingle_floor_v1(
        &mut self,
        submit: &ShingleFloorSubmitV1,
    ) -> Result<ShingleSubmissionReceipt, ShingleSubmitError>;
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
    /// Logical 80-byte frame state. Render0 transports this through storage
    /// binding 1 because its vertex-shader path has no general push constants.
    pub push: FramePush,
    /// Hint for a logical cache-invalidate policy. The vGPU grant instead
    /// relies on owner buffer upload flushes before GPU access.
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

/// Small realm-independent bridge retained for CPU tests and bring-up sinks.
/// TRUEOS Blueprints use [`ShingleFloorSubmitV1`] through `Device` instead.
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

#[cfg(test)]
mod tests {
    use super::*;

    fn valid_submit() -> ShingleFloorSubmitV1 {
        ShingleFloorSubmitV1 {
            shader_package_digest: SHINGLE_WGSL_FNV1A64,
            slab_generation: 1,
            reserved: [0; 7],
            slab_byte_offset: 4096,
            slab_byte_length: 4096,
            active_count: 20,
            capacity: 64,
            push: FramePush::ortho(960.0, 540.0, 12.5, 20),
        }
    }

    #[test]
    fn shingle_floor_submit_is_bounded_and_fail_closed() {
        let submit = valid_submit();
        assert_eq!(core::mem::size_of::<FramePush>(), 80);
        assert_eq!(submit.push.as_bytes().len(), 80);
        assert_eq!(submit.validate(SHINGLE_WGSL_FNV1A64), Ok(()));

        let mut wrong = submit;
        wrong.shader_package_digest ^= 1;
        assert_eq!(
            wrong.validate(SHINGLE_WGSL_FNV1A64),
            Err(ShingleSubmitError::UntrustedShaderPackage)
        );
        let mut wrong = submit;
        wrong.slab_generation = 2;
        assert_eq!(
            wrong.validate(SHINGLE_WGSL_FNV1A64),
            Err(ShingleSubmitError::InvalidSlabGeneration)
        );
        let mut wrong = submit;
        wrong.slab_byte_offset += 1;
        assert_eq!(
            wrong.validate(SHINGLE_WGSL_FNV1A64),
            Err(ShingleSubmitError::UnalignedSlabOffset)
        );
        let mut wrong = submit;
        wrong.slab_byte_length -= 64;
        assert_eq!(
            wrong.validate(SHINGLE_WGSL_FNV1A64),
            Err(ShingleSubmitError::SlabTooSmall)
        );
        let mut wrong = submit;
        wrong.push.shingle_count = 19;
        assert_eq!(
            wrong.validate(SHINGLE_WGSL_FNV1A64),
            Err(ShingleSubmitError::CountMismatch)
        );
        let mut wrong = submit;
        wrong.push.time_sec = f32::NAN;
        assert_eq!(
            wrong.validate(SHINGLE_WGSL_FNV1A64),
            Err(ShingleSubmitError::NonFinitePushConstants)
        );
    }

    #[test]
    fn shingle_floor_submit_v2_validates_atlas_bounds() {
        let atlas = AtlasLayout::new(256, 256, 2);
        let submit = ShingleFloorSubmitV2 {
            shader_package_digest: SHINGLE_V2_WGSL_FNV1A64,
            slab_generation: 0,
            reserved: [0; 7],
            slab_byte_offset: 0,
            slab_byte_length: 4096,
            active_count: 20,
            capacity: 64,
            atlas_byte_offset: 0,
            atlas_byte_length: atlas.total_bytes() as u64,
            push: FramePushV2::ortho(960.0, 540.0, 0.0, 20, atlas),
        };
        assert_eq!(core::mem::size_of::<FramePushV2>(), 96);
        assert_eq!(submit.push.as_bytes().len(), 96);
        assert_eq!(
            submit.validate(SHINGLE_V2_WGSL_FNV1A64),
            Ok(())
        );

        let mut misaligned = submit;
        misaligned.atlas_byte_offset = 1;
        assert_eq!(
            misaligned.validate(SHINGLE_V2_WGSL_FNV1A64),
            Err(ShingleSubmitError::UnalignedAtlasOffset)
        );

        let mut too_small = submit;
        too_small.atlas_byte_length = 256 * 256;
        assert_eq!(
            too_small.validate(SHINGLE_V2_WGSL_FNV1A64),
            Err(ShingleSubmitError::AtlasByteRange)
        );

        let mut unused = submit;
        unused.push.atlas_page_count = 0;
        unused.push.atlas_page_width = 0;
        unused.push.atlas_page_height = 0;
        unused.atlas_byte_offset = 0;
        unused.atlas_byte_length = 0;
        assert_eq!(unused.validate(SHINGLE_V2_WGSL_FNV1A64), Ok(()));
    }
}
