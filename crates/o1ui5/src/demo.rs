//! Two-representation O1UI5 demo for TRUEOS `ui4` and `vlayer`/`vgpu`.
//!
//! The default view is the original mostly-static dashboard with one O(1)
//! slider animation. [`OwnedDemo`] also keeps a second retained slab for the
//! shingle-tree generator so a Blueprint can swap between both representations
//! at runtime while leaving the hidden view untouched.

use crate::atlas::AtlasLayout;
use crate::pipe::{
    FramePushV2, ShingleFloorSubmitV2, ShingleSink, ShingleSubmissionReceipt,
    ShingleSubmitError, SHINGLE_V2_WGSL_FNV1A64,
};
use crate::ring::{RingAcquireError, SlabRing};
use crate::scene::{rgba, rgba_to_xrgb, Cmd, Handle, Scene, Shingle};
use crate::tree::{TreeGenerator, TREE_SLAB_CAPACITY};

/// Backing capacity for the default static dashboard representation.
pub const STATIC_SLAB_CAPACITY: usize = 64;
const MAX_SOFTWARE_ORDER: usize = TREE_SLAB_CAPACITY;

/// Selectable retained representations held by [`OwnedDemo`].
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum DemoMode {
    DefaultUi,
    ShingleTree,
}

impl DemoMode {
    pub const fn label(self) -> &'static str {
        match self {
            Self::DefaultUi => "default-ui",
            Self::ShingleTree => "shingle-tree",
        }
    }

    pub const fn title(self) -> &'static str {
        match self {
            Self::DefaultUi => "o1ui5 demo | default ui | Space: shingle tree",
            Self::ShingleTree => "o1ui5 demo | shingle tree | Space: default ui",
        }
    }
}

/// Minimal SVG scene loaded once at startup in O(n).
/// - Root 0: Baseline root shingle covering the viewport (enlarged on resize)
/// - Root 1: Top bar (`rect`, widened on resize)
/// - Root 2: Main panel (`<g>`) with background, header, 3 rows, slider track & thumb
/// - Root 3: Independent status card (`<g>`) proving multi-root geometry
pub const DEMO_SVG: &[u8] = br##"<svg viewBox="0 0 960 540">
  <rect x="0" y="0" width="960" height="540" fill="#0D1119" data-z="0.01" />
  <rect x="0" y="0" width="960" height="36" fill="#141821" data-z="0.05" />
  <rect x="16" y="10" width="88" height="16" fill="#F2C94C" data-z="0.06" />
  <rect x="116" y="12" width="140" height="12" fill="#2B3245" data-z="0.06" />

  <g transform="translate(48, 72) scale(1, 1)" data-z="0.10">
    <rect x="0" y="0" width="460" height="260" fill="#181D27" data-z="0.01" />
    <rect x="0" y="0" width="460" height="34" fill="#232A38" data-z="0.02" />
    <rect x="16" y="11" width="110" height="12" fill="#E6E8EF" data-z="0.03" />
    <rect x="424" y="11" width="20" height="12" fill="#F2C94C" data-z="0.03" />

    <rect x="16" y="54" width="428" height="28" fill="#1F2533" data-z="0.02" />
    <rect x="16" y="92" width="320" height="28" fill="#1F2533" data-z="0.02" />
    <rect x="16" y="130" width="384" height="28" fill="#1F2533" data-z="0.02" />

    <rect x="16" y="196" width="428" height="10" fill="#2E364A" data-z="0.03" />
    <rect x="16" y="185" width="24" height="32" fill="#F2C94C" data-z="0.04" />
  </g>

  <g transform="translate(544, 72) scale(1, 1)" data-z="0.10">
    <rect x="0" y="0" width="240" height="168" fill="#181D27" data-z="0.01" />
    <rect x="0" y="0" width="240" height="28" fill="#232A38" data-z="0.02" />
    <rect x="16" y="48" width="208" height="14" fill="#3B82F6" data-z="0.02" />
    <rect x="16" y="74" width="164" height="14" fill="#10B981" data-z="0.02" />
    <rect x="16" y="100" width="188" height="14" fill="#F2C94C" data-z="0.02" />
    <rect x="16" y="126" width="112" height="14" fill="#EC4899" data-z="0.02" />
  </g>
</svg>"##;

/// Slot indices assigned deterministically by `DEMO_SVG` order.
const BASE_ROOT: Handle = Handle(0);
const TOP_BAR: Handle = Handle(1);
const PANEL_GROUP: Handle = Handle(4);
const ACCENT_BADGE: Handle = Handle(8);
const SLIDER_THUMB: Handle = Handle(13);
const TOP_BAR_HEIGHT: f32 = 36.0;
const INITIAL_VIEWPORT_W: f32 = 960.0;
const INITIAL_VIEWPORT_H: f32 = 540.0;
const SLIDER_MIN_X: f32 = 16.0;
const SLIDER_SPAN_X: f32 = 404.0;

pub struct Demo<'a> {
    pub scene: Scene<'a>,
    pub width: f32,
    pub height: f32,
    pub time_sec: f32,
    slider_t: f32,
    slider_dir: f32,
}

impl<'a> Demo<'a> {
    /// Initialize the default static dashboard into a caller-owned slab.
    pub fn init(slab: &'a mut [Shingle], width: f32, height: f32) -> Self {
        let mut scene = Scene::new(slab);
        let _ = scene.load_svg(DEMO_SVG);
        Self {
            scene,
            width,
            height,
            time_sec: 0.0,
            slider_t: 0.25,
            slider_dir: 1.0,
        }
    }

    /// Advance the animated slider in strictly O(1) (2 slab writes total).
    pub fn step(&mut self, dt_sec: f32) {
        advance(
            &mut self.scene,
            &mut self.time_sec,
            &mut self.slider_t,
            &mut self.slider_dir,
            dt_sec,
        );
    }

    /// Drag the entire panel and all 9 child shingles with a single O(1) write.
    pub fn drag_panel(&mut self, dx: f32, dy: f32) {
        self.scene.apply(Cmd::Translate(PANEL_GROUP, [dx, dy, 0.0]));
    }

    /// Resize the viewport by enlarging only the baseline root shingle and top
    /// bar in O(1), keeping all panels, slider, and cards in absolute pixels.
    pub fn resize(&mut self, width: f32, height: f32) {
        let w = width.max(1.0);
        let h = height.max(1.0);
        self.width = w;
        self.height = h;
        self.scene.apply(Cmd::SetDiag(BASE_ROOT, [w, h]));
        self.scene.apply(Cmd::SetDiag(TOP_BAR, [w, TOP_BAR_HEIGHT]));
    }

    /// Build the current V2 descriptor for a realm-independent sink.
    pub fn build_submit_v2(&self) -> ShingleFloorSubmitV2 {
        let active = self.scene.active_count();
        ShingleFloorSubmitV2 {
            shader_package_digest: SHINGLE_V2_WGSL_FNV1A64,
            slab_generation: 0,
            reserved: [0; 7],
            slab_byte_offset: 0,
            slab_byte_length: (STATIC_SLAB_CAPACITY * core::mem::size_of::<Shingle>()) as u64,
            active_count: active,
            capacity: STATIC_SLAB_CAPACITY as u32,
            atlas_byte_offset: 0,
            atlas_byte_length: 0,
            push: FramePushV2::ortho(
                self.width,
                self.height,
                self.time_sec,
                active,
                AtlasLayout::new(0, 0, 0),
            ),
        }
    }

    /// Submit the V2 descriptor to a TRUEOS-V-compatible sink.
    pub fn submit_vgpu<S: ShingleSink>(
        &self,
        sink: &mut S,
    ) -> Result<ShingleSubmissionReceipt, ShingleSubmitError> {
        let submit = self.build_submit_v2();
        submit.validate(SHINGLE_V2_WGSL_FNV1A64)?;
        sink.submit_shingle_floor(&submit)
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

/// Self-contained form of the demo with two independently retained views: the
/// default static dashboard and the optional shingle-tree generator.
pub struct OwnedDemo {
    static_ring: SlabRing<STATIC_SLAB_CAPACITY>,
    tree_ring: SlabRing<TREE_SLAB_CAPACITY>,
    tree: TreeGenerator,
    mode: DemoMode,
    pub width: f32,
    pub height: f32,
    pub time_sec: f32,
    slider_t: f32,
    slider_dir: f32,
    pending_viewport_resize: Option<[f32; 2]>,
}

impl OwnedDemo {
    /// Load the default dashboard and prepare the alternate tree representation.
    pub fn init(width: f32, height: f32) -> Self {
        let mut static_ring = SlabRing::<STATIC_SLAB_CAPACITY>::new();
        let report = static_ring.load_svg(DEMO_SVG);
        debug_assert!(!report.truncated);

        let mut tree_ring = SlabRing::<TREE_SLAB_CAPACITY>::new();
        let mut tree = TreeGenerator::new(width, height);
        // Keep generation zero as a coherent baseline for the alternate view.
        // Its queued edits mirror into generation one on the first tree step.
        let _ = tree_ring.begin_write(u64::MAX);
        tree.ensure_initialized(&mut tree_ring);
        tree_ring.commit_submitted(0);

        let mut demo = Self {
            static_ring,
            tree_ring,
            tree,
            mode: DemoMode::DefaultUi,
            width: INITIAL_VIEWPORT_W,
            height: INITIAL_VIEWPORT_H,
            time_sec: 0.0,
            slider_t: 0.25,
            slider_dir: 1.0,
            pending_viewport_resize: None,
        };
        let w = width.max(1.0);
        let h = height.max(1.0);
        if w != INITIAL_VIEWPORT_W || h != INITIAL_VIEWPORT_H {
            demo.set_viewport(w, h);
        }
        demo
    }

    pub const fn mode(&self) -> DemoMode {
        self.mode
    }

    pub fn set_mode(&mut self, mode: DemoMode) -> DemoMode {
        self.mode = mode;
        mode
    }

    pub fn toggle_mode(&mut self) -> DemoMode {
        self.mode = match self.mode {
            DemoMode::DefaultUi => DemoMode::ShingleTree,
            DemoMode::ShingleTree => DemoMode::DefaultUi,
        };
        self.mode
    }

    /// Record a viewport extent for both retained views. The visible view
    /// applies it on its next timeline-gated write; the hidden view catches up
    /// when it is selected again.
    pub fn set_viewport(&mut self, width: f32, height: f32) {
        let w = width.max(1.0);
        let h = height.max(1.0);
        self.width = w;
        self.height = h;
        self.pending_viewport_resize = Some([w, h]);
        self.tree.set_viewport(w, h);
    }

    pub fn active_count(&self) -> u32 {
        match self.mode {
            DemoMode::DefaultUi => self.static_ring.active_count(),
            DemoMode::ShingleTree => self.tree_ring.active_count(),
        }
    }

    pub fn live_count(&self) -> u32 {
        match self.mode {
            DemoMode::DefaultUi => self.static_ring.active_count(),
            DemoMode::ShingleTree => self.tree.live_count(),
        }
    }

    pub fn capacity(&self) -> usize {
        match self.mode {
            DemoMode::DefaultUi => STATIC_SLAB_CAPACITY,
            DemoMode::ShingleTree => TREE_SLAB_CAPACITY,
        }
    }

    pub fn generation_index(&self) -> usize {
        match self.mode {
            DemoMode::DefaultUi => self.static_ring.generation_index(),
            DemoMode::ShingleTree => self.tree_ring.generation_index(),
        }
    }

    pub const fn generation_byte_len(&self) -> usize {
        match self.mode {
            DemoMode::DefaultUi => SlabRing::<STATIC_SLAB_CAPACITY>::generation_byte_len(),
            DemoMode::ShingleTree => SlabRing::<TREE_SLAB_CAPACITY>::generation_byte_len(),
        }
    }

    pub fn generation_bytes(&self, generation: usize) -> &[u8] {
        match self.mode {
            DemoMode::DefaultUi => self.static_ring.generation_bytes(generation),
            DemoMode::ShingleTree => self.tree_ring.generation_bytes(generation),
        }
    }

    /// Apply one frame of the visible representation without timeline gating.
    pub fn step(&mut self, dt_sec: f32) {
        let _ = self
            .step_gated(dt_sec, u64::MAX)
            .expect("unbounded CPU demo never blocks a slab generation");
        self.commit_submitted(0);
    }

    /// Advance only the visible representation after its next slab generation's
    /// prior GPU timeline point has retired. The hidden view stays unchanged.
    pub fn step_gated(
        &mut self,
        dt_sec: f32,
        retired_timeline: u64,
    ) -> Result<usize, RingAcquireError> {
        match self.mode {
            DemoMode::DefaultUi => self.step_static(dt_sec, retired_timeline),
            DemoMode::ShingleTree => self.step_tree(dt_sec, retired_timeline),
        }
    }

    fn step_static(
        &mut self,
        dt_sec: f32,
        retired_timeline: u64,
    ) -> Result<usize, RingAcquireError> {
        let generation = self.static_ring.begin_write(retired_timeline)?;
        if let Some([w, h]) = self.pending_viewport_resize.take() {
            self.static_ring.apply(Cmd::SetDiag(BASE_ROOT, [w, h]));
            self.static_ring.apply(Cmd::SetDiag(TOP_BAR, [w, TOP_BAR_HEIGHT]));
        }
        self.time_sec += dt_sec;
        self.slider_t += dt_sec * 0.45 * self.slider_dir;
        if self.slider_t >= 1.0 {
            self.slider_t = 1.0;
            self.slider_dir = -1.0;
        } else if self.slider_t <= 0.0 {
            self.slider_t = 0.0;
            self.slider_dir = 1.0;
        }
        let t = self.slider_t;
        let eased = t * t * (3.0 - 2.0 * t);
        let thumb_x = SLIDER_MIN_X + eased * SLIDER_SPAN_X;
        self.static_ring
            .apply(Cmd::SetOrigin(SLIDER_THUMB, [thumb_x, 185.0, 0.04]));
        let green = (140.0 + eased * 85.0) as u8;
        self.static_ring
            .apply(Cmd::SetColor(ACCENT_BADGE, rgba(242, green, 76, 255)));
        Ok(generation)
    }

    fn step_tree(
        &mut self,
        dt_sec: f32,
        retired_timeline: u64,
    ) -> Result<usize, RingAcquireError> {
        let generation = self.tree_ring.begin_write(retired_timeline)?;
        self.tree.step(&mut self.tree_ring, dt_sec);
        Ok(generation)
    }

    pub fn drag_panel(&mut self, dx: f32, dy: f32) {
        if self.mode == DemoMode::DefaultUi {
            self.static_ring
                .apply(Cmd::Translate(PANEL_GROUP, [dx, dy, 0.0]));
        }
    }

    /// Build the one-crossing V2 descriptor for the visible representation.
    pub fn build_submit_v2(&self) -> ShingleFloorSubmitV2 {
        match self.mode {
            DemoMode::DefaultUi => {
                let generation = self.static_ring.generation_index();
                let active = self.static_ring.active_count();
                ShingleFloorSubmitV2 {
                    shader_package_digest: SHINGLE_V2_WGSL_FNV1A64,
                    slab_generation: generation as u8,
                    reserved: [0; 7],
                    slab_byte_offset: SlabRing::<STATIC_SLAB_CAPACITY>::generation_byte_offset(
                        generation,
                    ) as u64,
                    slab_byte_length: SlabRing::<STATIC_SLAB_CAPACITY>::generation_byte_len()
                        as u64,
                    active_count: active,
                    capacity: STATIC_SLAB_CAPACITY as u32,
                    atlas_byte_offset: 0,
                    atlas_byte_length: 0,
                    push: FramePushV2::ortho(
                        self.width,
                        self.height,
                        self.time_sec,
                        active,
                        AtlasLayout::new(0, 0, 0),
                    ),
                }
            }
            DemoMode::ShingleTree => {
                let generation = self.tree_ring.generation_index();
                let active = self.tree_ring.active_count();
                ShingleFloorSubmitV2 {
                    shader_package_digest: SHINGLE_V2_WGSL_FNV1A64,
                    slab_generation: generation as u8,
                    reserved: [0; 7],
                    slab_byte_offset: SlabRing::<TREE_SLAB_CAPACITY>::generation_byte_offset(
                        generation,
                    ) as u64,
                    slab_byte_length: SlabRing::<TREE_SLAB_CAPACITY>::generation_byte_len()
                        as u64,
                    active_count: active,
                    capacity: TREE_SLAB_CAPACITY as u32,
                    atlas_byte_offset: 0,
                    atlas_byte_length: 0,
                    push: FramePushV2::ortho(
                        self.width,
                        self.height,
                        self.tree.time_sec(),
                        active,
                        AtlasLayout::new(0, 0, 0),
                    ),
                }
            }
        }
    }

    pub fn flush_dirty_lines(&mut self, flush: impl FnMut(usize, usize)) {
        match self.mode {
            DemoMode::DefaultUi => self.static_ring.flush_dirty_lines(flush),
            DemoMode::ShingleTree => self.tree_ring.flush_dirty_lines(flush),
        }
    }

    pub fn take_dirty_span(&mut self) -> Option<(usize, usize)> {
        match self.mode {
            DemoMode::DefaultUi => self.static_ring.take_dirty_span(),
            DemoMode::ShingleTree => self.tree_ring.take_dirty_span(),
        }
    }

    pub fn commit_submitted(&mut self, timeline_point: u64) -> usize {
        match self.mode {
            DemoMode::DefaultUi => self.static_ring.commit_submitted(timeline_point),
            DemoMode::ShingleTree => self.tree_ring.commit_submitted(timeline_point),
        }
    }

    pub fn blit_ui4_rgba(&mut self, fb: &mut [u8], width: u32, height: u32, stride_bytes: usize) {
        match self.mode {
            DemoMode::DefaultUi => {
                let scene = self.static_ring.submitted_scene();
                blit_rgba(&scene, fb, width, height, stride_bytes);
            }
            DemoMode::ShingleTree => {
                let scene = self.tree_ring.submitted_scene();
                blit_rgba(&scene, fb, width, height, stride_bytes);
            }
        }
    }
}

fn advance(
    scene: &mut Scene<'_>,
    time_sec: &mut f32,
    slider_t: &mut f32,
    slider_dir: &mut f32,
    dt_sec: f32,
) {
    *time_sec += dt_sec;
    *slider_t += dt_sec * 0.45 * *slider_dir;
    if *slider_t >= 1.0 {
        *slider_t = 1.0;
        *slider_dir = -1.0;
    } else if *slider_t <= 0.0 {
        *slider_t = 0.0;
        *slider_dir = 1.0;
    }

    let t = *slider_t;
    let eased = t * t * (3.0 - 2.0 * t);
    let thumb_x = SLIDER_MIN_X + eased * SLIDER_SPAN_X;
    scene.apply(Cmd::SetOrigin(SLIDER_THUMB, [thumb_x, 185.0, 0.04]));
    let g = (140.0 + eased * 85.0) as u8;
    scene.apply(Cmd::SetColor(ACCENT_BADGE, rgba(242, g, 76, 255)));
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
    fn owned_demo_defaults_to_static_ui_and_animates_in_place() {
        let width = 960u32;
        let height = 540u32;
        let stride = width as usize * 4;
        let mut frame = vec![0u8; stride * height as usize];
        let mut demo = OwnedDemo::init(width as f32, height as f32);

        assert_eq!(demo.mode(), DemoMode::DefaultUi);
        assert_eq!(demo.active_count(), 21);
        assert_eq!(demo.live_count(), 21);
        assert_eq!(
            demo.generation_byte_len(),
            STATIC_SLAB_CAPACITY * core::mem::size_of::<Shingle>()
        );
        assert_eq!(demo.take_dirty_span(), Some((0, 21 * 64)));
        demo.blit_ui4_rgba(&mut frame, width, height, stride);
        assert_eq!(&frame[(20 * stride) + 500 * 4..][..4], &[20, 24, 33, 255]);
        assert_eq!(&frame[(300 * stride) + 600 * 4..][..4], &[13, 17, 25, 255]);
        assert!(frame.chunks_exact(4).all(|pixel| pixel[3] == 255));
        let before = frame.clone();

        demo.step(0.2);
        assert_eq!(demo.take_dirty_span(), Some((0, 21 * 64)));
        demo.step(0.2);
        assert_eq!(demo.take_dirty_span(), Some((8 * 64, 6 * 64)));
        demo.blit_ui4_rgba(&mut frame, width, height, stride);
        assert_ne!(frame, before);
        assert!(frame.chunks_exact(4).all(|pixel| pixel[3] == 255));
    }

    #[test]
    fn owned_demo_static_resize_enlarges_baseline_root_and_keeps_children_absolute() {
        let mut demo = OwnedDemo::init(960.0, 540.0);
        demo.set_viewport(1400.0, 800.0);
        assert_eq!(demo.step_gated(0.016, u64::MAX), Ok(0));

        let submit = demo.build_submit_v2();
        assert_eq!(submit.push.viewport, [1400.0, 800.0]);
        assert_eq!(
            demo.static_ring.current_slice()[BASE_ROOT.0 as usize].diag,
            [1400.0, 800.0]
        );
        assert_eq!(
            demo.static_ring.current_slice()[TOP_BAR.0 as usize].diag,
            [1400.0, TOP_BAR_HEIGHT]
        );
        assert_eq!(
            demo.static_ring.current_slice()[PANEL_GROUP.0 as usize].origin,
            [48.0, 72.0, 0.10]
        );
        assert_eq!(
            demo.static_ring.current_slice()[14].origin,
            [544.0, 72.0, 0.10]
        );
        demo.commit_submitted(1);

        assert_eq!(demo.step_gated(0.016, u64::MAX), Ok(1));
        assert_eq!(
            demo.static_ring.current_slice()[BASE_ROOT.0 as usize].diag,
            [1400.0, 800.0]
        );
        assert_eq!(
            demo.static_ring.current_slice()[TOP_BAR.0 as usize].diag,
            [1400.0, TOP_BAR_HEIGHT]
        );
    }

    #[test]
    fn representation_toggle_keeps_the_hidden_view_idle() {
        let mut demo = OwnedDemo::init(960.0, 540.0);
        assert_eq!(demo.mode(), DemoMode::DefaultUi);
        demo.step_gated(0.2, u64::MAX).unwrap();
        let _ = demo.take_dirty_span();
        demo.commit_submitted(1);
        let static_thumb_before = demo.static_ring.current_slice()[SLIDER_THUMB.0 as usize].origin;
        let static_time_before = demo.time_sec;

        assert_eq!(demo.toggle_mode(), DemoMode::ShingleTree);
        assert_eq!(
            demo.generation_byte_len(),
            TREE_SLAB_CAPACITY * core::mem::size_of::<Shingle>()
        );
        let tree_before = demo.live_count();
        assert!(tree_before >= 20);
        demo.step_gated(0.5, u64::MAX).unwrap();
        let _ = demo.take_dirty_span();
        demo.commit_submitted(2);
        let tree_after = demo.live_count();
        assert!(tree_after > tree_before);

        assert_eq!(demo.toggle_mode(), DemoMode::DefaultUi);
        assert_eq!(demo.active_count(), 21);
        demo.step_gated(0.2, u64::MAX).unwrap();
        let _ = demo.take_dirty_span();
        demo.commit_submitted(3);
        assert_eq!(demo.tree.live_count(), tree_after);
        assert_ne!(
            demo.static_ring.current_slice()[SLIDER_THUMB.0 as usize].origin,
            static_thumb_before
        );
        assert!(demo.time_sec > static_time_before);

        assert_eq!(demo.toggle_mode(), DemoMode::ShingleTree);
        demo.step_gated(0.5, u64::MAX).unwrap();
        assert!(demo.tree.live_count() > tree_after);
        let _ = demo.take_dirty_span();
        demo.commit_submitted(4);
    }

    #[test]
    fn tree_mode_resize_updates_world_transform_on_both_generations() {
        let mut demo = OwnedDemo::init(960.0, 540.0);
        demo.set_mode(DemoMode::ShingleTree);
        demo.set_viewport(1400.0, 800.0);
        assert_eq!(demo.step_gated(0.016, u64::MAX), Ok(1));

        let submit = demo.build_submit_v2();
        assert_eq!(submit.push.viewport, [1400.0, 800.0]);
        let expected_fit = 1400.0f32 / 960.0f32;
        assert_eq!(
            demo.tree_ring.current_slice()[0].origin,
            [700.0, 400.0, 0.0]
        );
        assert_eq!(
            demo.tree_ring.current_slice()[0].scale,
            [expected_fit, expected_fit]
        );
        demo.commit_submitted(1);

        assert_eq!(demo.step_gated(0.016, u64::MAX), Ok(0));
        assert_eq!(
            demo.tree_ring.current_slice()[0].origin,
            [700.0, 400.0, 0.0]
        );
        assert_eq!(
            demo.tree_ring.current_slice()[0].scale,
            [expected_fit, expected_fit]
        );
    }

    #[test]
    fn borrowed_demo_runs_the_default_ui_and_resizes() {
        let mut slab = [Shingle::HIDDEN; STATIC_SLAB_CAPACITY];
        let mut demo = Demo::init(&mut slab, 320.0, 180.0);
        assert_eq!(demo.scene.active_count(), 21);
        let thumb_before = demo.scene.get(SLIDER_THUMB).unwrap().origin[0];
        demo.step(0.2);
        assert_ne!(demo.scene.get(SLIDER_THUMB).unwrap().origin[0], thumb_before);
        demo.resize(640.0, 360.0);
        assert_eq!(demo.scene.get(BASE_ROOT).unwrap().diag, [640.0, 360.0]);
        let mut frame = vec![0u32; 160 * 90];
        demo.blit_ui4_xrgb(&mut frame, 160, 90, 160);
        assert!(frame.iter().any(|&pixel| pixel == 0x000D_1119));
    }
}
