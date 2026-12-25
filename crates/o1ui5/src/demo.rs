//! Plug-and-play O1UI5 shingle-tree demo for TRUEOS `ui4` and `vlayer`/`vgpu`.
//!
//! The demo starts with a small seed box and grows a hierarchy of colored
//! shingle colonies across the frame. It continuously spawns and prunes
//! branches, moves and resizes canopies, shrinks whole colonies with one
//! parent transform, removes expired subtrees, and recycles their slab slots.

use crate::pipe::{FramePush, ShingleBatch, ShingleFloorSubmitV1, VgpuSink, SHINGLE_WGSL_FNV1A64};
use crate::ring::{RingAcquireError, SlabRing};
use crate::scene::{rgba, rgba_to_xrgb, Scene, Shingle};
use crate::tree::{TreeGenerator, TREE_SLAB_CAPACITY};

const MAX_SOFTWARE_ORDER: usize = TREE_SLAB_CAPACITY;

pub struct Demo<'a> {
    pub scene: Scene<'a>,
    pub width: f32,
    pub height: f32,
    tree: TreeGenerator,
}

impl<'a> Demo<'a> {
    /// Initialize the shingle tree into a caller-owned `Shingle` slab.
    pub fn init(slab: &'a mut [Shingle], width: f32, height: f32) -> Self {
        let mut scene = Scene::new(slab);
        let mut tree = TreeGenerator::new(width, height);
        tree.ensure_initialized(&mut scene);
        Self {
            scene,
            width: width.max(1.0),
            height: height.max(1.0),
            tree,
        }
    }

    /// Advance the generator by one frame. A paused generator makes no edits.
    pub fn step(&mut self, dt_sec: f32) {
        self.tree.step(&mut self.scene, dt_sec);
    }

    pub fn live_count(&self) -> u32 {
        self.tree.live_count()
    }

    pub fn is_paused(&self) -> bool {
        self.tree.is_paused()
    }

    pub fn set_paused(&mut self, paused: bool) {
        self.tree.set_paused(paused);
    }

    pub fn toggle_paused(&mut self) -> bool {
        self.tree.toggle_paused()
    }

    /// Resize the viewport by updating only the world transform in O(1).
    pub fn resize(&mut self, width: f32, height: f32) {
        self.width = width.max(1.0);
        self.height = height.max(1.0);
        self.tree.set_viewport(self.width, self.height);
        self.tree.apply_pending_resize(&mut self.scene);
    }

    /// Hardware path: dispatch 1 instanced draw call to TRUEOS `vlayer` / `vgpu`.
    pub fn submit_vgpu<S: VgpuSink>(&self, sink: &mut S) -> Result<(), &'static str> {
        let batch = ShingleBatch::from_scene(
            &self.scene,
            self.width,
            self.height,
            self.tree.time_sec(),
        );
        sink.submit_shingles(&batch)
    }

    /// Software-blit the exact same shingle scene into an XRGB8888 framebuffer
    /// (`0x00RRGGBB`) with zero allocations.
    pub fn blit_ui4_xrgb(&self, fb: &mut [u32], width: u32, height: u32, stride_pixels: u32) {
        blit_xrgb(&self.scene, fb, width, height, stride_pixels);
    }

    /// Software-blit the same scene into UI4's premultiplied RGBA8 surface.
    pub fn blit_ui4_rgba(&self, fb: &mut [u8], width: u32, height: u32, stride_bytes: usize) {
        blit_rgba(&self.scene, fb, width, height, stride_bytes);
    }
}

/// Self-contained form of [`Demo`] for kernel owners that need to store the
/// shingle slab, scene state, and UI4 window in one place without a self-borrow.
pub struct OwnedDemo {
    pub ring: SlabRing<TREE_SLAB_CAPACITY>,
    pub width: f32,
    pub height: f32,
    tree: TreeGenerator,
}

impl OwnedDemo {
    /// Build the seed tree in a fixed no_std slab once at startup.
    pub fn init(width: f32, height: f32) -> Self {
        let mut ring = SlabRing::<TREE_SLAB_CAPACITY>::new();
        let mut tree = TreeGenerator::new(width, height);
        // Make generation zero a coherent baseline for blit/debug inspection.
        // Its queued edits mirror into generation one on the first real step.
        let _ = ring.begin_write(u64::MAX);
        tree.ensure_initialized(&mut ring);
        ring.commit_submitted(0);
        Self {
            ring,
            width: width.max(1.0),
            height: height.max(1.0),
            tree,
        }
    }

    /// Record a viewport change; the world transform is updated on the next
    /// timeline-gated write generation.
    pub fn set_viewport(&mut self, width: f32, height: f32) {
        self.width = width.max(1.0);
        self.height = height.max(1.0);
        self.tree.set_viewport(self.width, self.height);
    }

    pub fn active_count(&self) -> u32 {
        self.ring.active_count()
    }

    pub fn live_count(&self) -> u32 {
        self.tree.live_count()
    }

    pub fn is_paused(&self) -> bool {
        self.tree.is_paused()
    }

    pub fn set_paused(&mut self, paused: bool) {
        self.tree.set_paused(paused);
    }

    pub fn toggle_paused(&mut self) -> bool {
        self.tree.toggle_paused()
    }

    /// Apply one frame of retained-slab mutations without timeline gating.
    pub fn step(&mut self, dt_sec: f32) {
        let _ = self
            .step_gated(dt_sec, u64::MAX)
            .expect("unbounded CPU demo never blocks a slab generation");
        self.ring.commit_submitted(0);
    }

    /// Advance only after the next slab generation's prior GPU timeline point
    /// has retired. The caller commits the returned GPU point after submission.
    pub fn step_gated(
        &mut self,
        dt_sec: f32,
        retired_timeline: u64,
    ) -> Result<usize, RingAcquireError> {
        let generation = self.ring.begin_write(retired_timeline)?;
        self.tree.step(&mut self.ring, dt_sec);
        Ok(generation)
    }

    /// Build the one-crossing descriptor for the current slab generation.
    pub fn build_submit_v1(&self) -> ShingleFloorSubmitV1 {
        let generation = self.ring.generation_index();
        let active = self.ring.active_count();
        ShingleFloorSubmitV1 {
            shader_package_digest: SHINGLE_WGSL_FNV1A64,
            slab_generation: generation as u8,
            reserved: [0; 7],
            slab_byte_offset: SlabRing::<TREE_SLAB_CAPACITY>::generation_byte_offset(generation)
                as u64,
            slab_byte_length: SlabRing::<TREE_SLAB_CAPACITY>::generation_byte_len() as u64,
            active_count: active,
            capacity: self.ring.capacity() as u32,
            push: FramePush::ortho(self.width, self.height, self.tree.time_sec(), active),
        }
    }

    pub fn flush_dirty_lines(&mut self, flush: impl FnMut(usize, usize)) {
        self.ring.flush_dirty_lines(flush);
    }

    pub fn take_dirty_span(&mut self) -> Option<(usize, usize)> {
        self.ring.take_dirty_span()
    }

    pub fn commit_submitted(&mut self, timeline_point: u64) -> usize {
        self.ring.commit_submitted(timeline_point)
    }

    pub fn blit_ui4_rgba(&mut self, fb: &mut [u8], width: u32, height: u32, stride_bytes: usize) {
        let scene = self.ring.submitted_scene();
        blit_rgba(&scene, fb, width, height, stride_bytes);
    }
}

fn visible_order(scene: &Scene<'_>) -> ([(u32, f32); MAX_SOFTWARE_ORDER], usize) {
    let mut order = [(0, 0.0); MAX_SOFTWARE_ORDER];
    let mut count = 0usize;
    let active = scene.active_count();
    for i in 0..active {
        if count >= order.len() {
            break;
        }
        let s = &scene.as_slice()[i as usize];
        if s.diag[0] <= 0.0 || s.diag[1] <= 0.0 || (s.color >> 24) == 0 {
            continue;
        }
        let (pos, _) = scene.resolve_world(i);
        order[count] = (i, pos[2]);
        count += 1;
    }

    // Insertion sort by world Z (back-to-front painter's order).
    for i in 1..count {
        let key = order[i];
        let mut j = i;
        while j > 0 && order[j - 1].1 > key.1 {
            order[j] = order[j - 1];
            j -= 1;
        }
        order[j] = key;
    }
    (order, count)
}

fn blit_xrgb(scene: &Scene<'_>, fb: &mut [u32], width: u32, height: u32, stride_pixels: u32) {
    let bg = rgba_to_xrgb(rgba(10, 11, 14, 255));
    for y in 0..height {
        let row = (y * stride_pixels) as usize;
        if row + width as usize > fb.len() {
            break;
        }
        fb[row..row + width as usize].fill(bg);
    }

    let (order, count) = visible_order(scene);

    for &(idx, _) in &order[..count] {
        let s = &scene.as_slice()[idx as usize];
        let (pos, size) = scene.resolve_world(idx);
        let x0 = (pos[0] as i32).max(0).min(width as i32) as u32;
        let y0 = (pos[1] as i32).max(0).min(height as i32) as u32;
        let x1 = ((pos[0] + size[0]) as i32).max(0).min(width as i32) as u32;
        let y1 = ((pos[1] + size[1]) as i32).max(0).min(height as i32) as u32;
        if x0 >= x1 || y0 >= y1 {
            continue;
        }
        let alpha = (s.color >> 24) & 0xFF;
        let sr = s.color & 0xFF;
        let sg = (s.color >> 8) & 0xFF;
        let sb = (s.color >> 16) & 0xFF;
        let solid = rgba_to_xrgb(s.color);

        for y in y0..y1 {
            let row = (y * stride_pixels) as usize;
            if row + x1 as usize > fb.len() {
                break;
            }
            if alpha == 255 {
                fb[row + x0 as usize..row + x1 as usize].fill(solid);
            } else {
                let inv = 255 - alpha;
                for px in &mut fb[row + x0 as usize..row + x1 as usize] {
                    let dr = (*px >> 16) & 0xFF;
                    let dg = (*px >> 8) & 0xFF;
                    let db = *px & 0xFF;
                    let r = (sr * alpha + dr * inv) / 255;
                    let g = (sg * alpha + dg * inv) / 255;
                    let b = (sb * alpha + db * inv) / 255;
                    *px = (r << 16) | (g << 8) | b;
                }
            }
        }
    }
}

fn blit_rgba(scene: &Scene<'_>, fb: &mut [u8], width: u32, height: u32, stride_bytes: usize) {
    let stride = stride_bytes.max(width as usize * 4);
    for y in 0..height {
        let row = y as usize * stride;
        let Some(dst) = fb.get_mut(row..row + width as usize * 4) else {
            break;
        };
        for pixel in dst.chunks_exact_mut(4) {
            pixel.copy_from_slice(&[10, 11, 14, 255]);
        }
    }

    let (order, count) = visible_order(scene);
    for &(idx, _) in &order[..count] {
        let s = &scene.as_slice()[idx as usize];
        let (pos, size) = scene.resolve_world(idx);
        let x0 = (pos[0] as i32).max(0).min(width as i32) as u32;
        let y0 = (pos[1] as i32).max(0).min(height as i32) as u32;
        let x1 = ((pos[0] + size[0]) as i32).max(0).min(width as i32) as u32;
        let y1 = ((pos[1] + size[1]) as i32).max(0).min(height as i32) as u32;
        if x0 >= x1 || y0 >= y1 {
            continue;
        }

        let r = (s.color & 0xFF) as u16;
        let g = ((s.color >> 8) & 0xFF) as u16;
        let b = ((s.color >> 16) & 0xFF) as u16;
        let alpha = ((s.color >> 24) & 0xFF) as u16;
        let inv = 255 - alpha;
        let sr = (r * alpha + 127) / 255;
        let sg = (g * alpha + 127) / 255;
        let sb = (b * alpha + 127) / 255;

        for y in y0..y1 {
            let row = y as usize * stride;
            let Some(row_pixels) = fb.get_mut(row..row + width as usize * 4) else {
                break;
            };
            for pixel in row_pixels[x0 as usize * 4..x1 as usize * 4].chunks_exact_mut(4) {
                let dst_alpha = u16::from(pixel[3]);
                for (dst, src_pre_mul) in pixel[..3].iter_mut().zip([sr, sg, sb]) {
                    *dst = (src_pre_mul + (u16::from(*dst) * inv + 127) / 255) as u8;
                }
                pixel[3] = (alpha + (dst_alpha * inv + 127) / 255).min(255) as u8;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    extern crate std;

    use super::*;
    use std::vec;

    #[test]
    fn owned_demo_grows_a_shingle_tree_and_writes_ui4_rgba() {
        let width = 160u32;
        let height = 90u32;
        let stride = width as usize * 4;
        let mut frame = vec![0u8; stride * height as usize];
        let mut demo = OwnedDemo::init(width as f32, height as f32);

        assert!(demo.live_count() >= 20);
        assert!(demo.active_count() >= 20);
        assert_eq!(demo.take_dirty_span(), None);
        demo.blit_ui4_rgba(&mut frame, width, height, stride);
        assert!(frame.chunks_exact(4).any(|pixel| pixel[..3] != [10, 11, 14]));
        assert!(frame.chunks_exact(4).all(|pixel| pixel[3] == 255));
        let before = frame.clone();

        for _ in 0..30 {
            demo.step(0.1);
        }
        assert!(demo.live_count() > 100);
        assert!(demo.active_count() <= TREE_SLAB_CAPACITY as u32);
        demo.blit_ui4_rgba(&mut frame, width, height, stride);
        assert_ne!(frame, before);
        assert!(frame.chunks_exact(4).all(|pixel| pixel[3] == 255));
    }

    #[test]
    fn paused_demo_stops_mutating_and_resumes() {
        let mut demo = OwnedDemo::init(320.0, 180.0);
        demo.step_gated(0.1, u64::MAX).unwrap();
        let _ = demo.take_dirty_span();
        demo.commit_submitted(1);
        demo.step_gated(0.1, u64::MAX).unwrap();
        let _ = demo.take_dirty_span();
        demo.commit_submitted(2);

        demo.set_paused(true);
        demo.step_gated(0.1, u64::MAX).unwrap();
        let _ = demo.take_dirty_span();
        demo.commit_submitted(3);
        demo.step_gated(0.1, u64::MAX).unwrap();
        assert_eq!(demo.take_dirty_span(), None);
        demo.commit_submitted(4);

        demo.set_paused(false);
        demo.step_gated(0.1, u64::MAX).unwrap();
        assert!(demo.take_dirty_span().is_some());
        demo.commit_submitted(5);
    }

    #[test]
    fn owned_demo_resize_updates_world_transform_on_both_generations() {
        let mut demo = OwnedDemo::init(960.0, 540.0);
        demo.set_viewport(1400.0, 800.0);
        assert_eq!(demo.step_gated(0.016, u64::MAX), Ok(1));

        let submit = demo.build_submit_v1();
        assert_eq!(submit.push.viewport, [1400.0, 800.0]);
        let expected_fit = 1400.0f32 / 960.0f32;
        assert_eq!(demo.ring.current_slice()[0].origin, [700.0, 400.0, 0.0]);
        assert_eq!(demo.ring.current_slice()[0].scale, [expected_fit, expected_fit]);
        demo.commit_submitted(1);

        // The mirrored world transform must also be present on generation zero.
        assert_eq!(demo.step_gated(0.016, u64::MAX), Ok(0));
        assert_eq!(demo.ring.current_slice()[0].origin, [700.0, 400.0, 0.0]);
        assert_eq!(demo.ring.current_slice()[0].scale, [expected_fit, expected_fit]);
    }

    #[test]
    fn borrowed_demo_grows_on_a_caller_slab_and_resizes() {
        let mut slab = [Shingle::HIDDEN; TREE_SLAB_CAPACITY];
        let mut demo = Demo::init(&mut slab, 160.0, 90.0);
        assert!(demo.live_count() >= 20);
        for _ in 0..10 {
            demo.step(0.1);
        }
        assert!(demo.live_count() > 50);
        demo.resize(640.0, 360.0);
        assert_eq!(demo.scene.get(crate::scene::Handle(0)).unwrap().origin, [320.0, 180.0, 0.0]);
        let mut frame = vec![0u32; 160 * 90];
        demo.blit_ui4_xrgb(&mut frame, 160, 90, 160);
        assert!(frame.iter().any(|&pixel| pixel != 0x000A_0B0E));
    }
}
