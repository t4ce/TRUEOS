//! Deterministic shingle-tree generator used by the O1UI5 demo.
//!
//! The generator keeps a small central seed box and a bounded pool of ten
//! hierarchical colonies. Every colony owns one invisible transform group,
//! a stack of translucent canopy shingles, and a branching tree of solid
//! boxes. Mutations stay local to the slab: grow/shrink a whole colony with
//! one group transform, move or rescale a branch subtree with one command,
//! and recycle released slot handles for newly forged shingles.

use crate::ring::SlabRing;
use crate::scene::{rgba, Cmd, Handle, Scene, Shingle, NO_PARENT};

/// Slab capacity sized for the demo's steady semi-stress workload.
pub const TREE_SLAB_CAPACITY: usize = 512;

const COLONY_COUNT: usize = 10;
const CANOPY_LAYERS: usize = 18;
const MAX_BRANCH_DEPTH: u8 = 5;
const MAX_CHILDREN: u8 = 3;

const DESIGN_WIDTH: f32 = 960.0;
const DESIGN_HEIGHT: f32 = 540.0;

// Tuned as a modest semi-stress demo rather than a capacity test: ten
// hierarchical colonies settle around 380-450 live shingles, whose layered
// translucent canopies produce several screens of blended fill per 960x540
// frame without saturating a UHD 770.
const COLONY_GROW_TIME: f32 = 1.5;
const COLONY_DIE_TIME: f32 = 2.2;
const BRANCH_GROW_TIME: f32 = 0.36;
const BRANCH_SHRINK_TIME: f32 = 0.62;
const PRUNE_INTERVAL: f32 = 0.9;

const SPAWN_PER_FRAME: usize = 4;
const GROW_UPDATES_PER_FRAME: usize = 12;
const MUTATIONS_PER_FRAME: usize = 24;

const NODE_FREE: u8 = 0;
const NODE_GROUP: u8 = 1;
const NODE_CANOPY: u8 = 2;
const NODE_BRANCH_GROWING: u8 = 3;
const NODE_BRANCH_ALIVE: u8 = 4;
const NODE_BRANCH_DYING: u8 = 5;

const PHASE_EMPTY: u8 = 0;
const PHASE_GROWING: u8 = 1;
const PHASE_ALIVE: u8 = 2;
const PHASE_DYING: u8 = 3;

const PALETTES: [[u8; 3]; 8] = [
    [72, 205, 255],  // cyan
    [255, 184, 74],  // amber
    [255, 102, 184], // rose
    [142, 112, 255], // violet
    [76, 224, 150],  // mint
    [255, 126, 92],  // coral
    [108, 164, 255], // blue
    [214, 232, 112], // lime
];

#[allow(clippy::approx_constant)]
const DIRECTIONS: [[f32; 2]; 8] = [
    [1.0, 0.0],
    [0.7071, 0.7071],
    [0.0, 1.0],
    [-0.7071, 0.7071],
    [-1.0, 0.0],
    [-0.7071, -0.7071],
    [0.0, -1.0],
    [0.7071, -0.7071],
];

// Indexed by branch depth - 1. Each depth is a smaller rectangle placed
// against a side of its parent so the tree fans out from the seed box.
const BRANCH_SIZES: [[f32; 2]; MAX_BRANCH_DEPTH as usize] = [
    [78.0, 52.0],
    [58.0, 38.0],
    [44.0, 29.0],
    [33.0, 22.0],
    [24.0, 16.0],
];

#[derive(Copy, Clone)]
struct Rng {
    state: u32,
}

impl Rng {
    const fn new(seed: u32) -> Self {
        Self {
            state: if seed == 0 { 1 } else { seed },
        }
    }

    #[inline]
    fn next_u32(&mut self) -> u32 {
        let mut x = self.state;
        x ^= x << 13;
        x ^= x >> 17;
        x ^= x << 5;
        self.state = x;
        x
    }

    #[inline]
    fn unit(&mut self) -> f32 {
        (self.next_u32() >> 8) as f32 * (1.0 / 16_777_216.0)
    }

    #[inline]
    fn range(&mut self, low: f32, high: f32) -> f32 {
        low + (high - low) * self.unit()
    }

    #[inline]
    fn index(&mut self, len: usize) -> usize {
        if len <= 1 {
            0
        } else {
            self.next_u32() as usize % len
        }
    }
}

#[inline]
fn clamp01(value: f32) -> f32 {
    if value <= 0.0 {
        0.0
    } else if value >= 1.0 {
        1.0
    } else {
        value
    }
}

#[inline]
fn smoothstep(value: f32) -> f32 {
    let t = clamp01(value);
    t * t * (3.0 - 2.0 * t)
}

#[inline]
fn triangle(time: f32) -> f32 {
    let frac = time - (time as i32 as f32);
    if frac < 0.5 {
        frac * 4.0 - 1.0
    } else {
        3.0 - frac * 4.0
    }
}

#[inline]
fn positive_extent(value: f32) -> f32 {
    if value >= 1.0 {
        value
    } else {
        1.0
    }
}

#[inline]
fn fit_scale(width: f32, height: f32) -> f32 {
    let sx = positive_extent(width) / DESIGN_WIDTH;
    let sy = positive_extent(height) / DESIGN_HEIGHT;
    let fit = if sx < sy { sx } else { sy };
    if fit < 0.05 {
        0.05
    } else if fit > 8.0 {
        8.0
    } else {
        fit
    }
}

#[inline]
fn mix_white(channel: u8, amount: f32) -> u8 {
    (channel as f32 + (255.0 - channel as f32) * amount + 0.5) as u8
}

fn canopy_color(palette: u8, seed: u32, shimmer: f32) -> u32 {
    let c = PALETTES[(palette as usize) & 7];
    let shade = 0.55 + ((seed >> 8) & 0xFF) as f32 * (0.45 / 255.0);
    let r = (c[0] as f32 * shade + 0.5) as u8;
    let g = (c[1] as f32 * shade + 0.5) as u8;
    let b = (c[2] as f32 * shade + 0.5) as u8;
    let base_alpha = 8i32 + ((seed >> 16) & 0x0F) as i32;
    let delta = (shimmer * 3.0) as i32;
    let alpha = if base_alpha + delta < 4 {
        4
    } else if base_alpha + delta > 32 {
        32
    } else {
        (base_alpha + delta) as u8
    };
    rgba(r, g, b, alpha)
}

fn branch_color(palette: u8, depth: u8, seed: u32) -> u32 {
    let c = PALETTES[(palette as usize) & 7];
    let variance = ((seed >> 8) & 0xFF) as f32 / 255.0;
    let lift = clamp01(0.12 + depth as f32 * 0.075 + variance * 0.20);
    let alpha = 188u8.saturating_add(((seed >> 16) & 0x3F) as u8);
    rgba(
        mix_white(c[0], lift),
        mix_white(c[1], lift),
        mix_white(c[2], lift),
        alpha,
    )
}

#[derive(Copy, Clone)]
struct NodeMeta {
    kind: u8,
    colony: u8,
    depth: u8,
    children: u8,
    parent: u32,
    seed: u32,
    age: f32,
    base_x: f32,
    base_y: f32,
}

const EMPTY_NODE: NodeMeta = NodeMeta {
    kind: NODE_FREE,
    colony: u8::MAX,
    depth: 0,
    children: 0,
    parent: NO_PARENT,
    seed: 0,
    age: 0.0,
    base_x: 0.0,
    base_y: 0.0,
};

impl NodeMeta {
    const fn new(
        kind: u8,
        colony: u8,
        depth: u8,
        parent: u32,
        seed: u32,
        base_x: f32,
        base_y: f32,
    ) -> Self {
        Self {
            kind,
            colony,
            depth,
            children: 0,
            parent,
            seed,
            age: 0.0,
            base_x,
            base_y,
        }
    }
}

#[derive(Copy, Clone)]
struct Colony {
    active: bool,
    phase: u8,
    slot: u8,
    palette: u8,
    canopy_goal: u8,
    canopy_count: u8,
    branch_target: u16,
    branch_count: u16,
    group: Handle,
    canopies: [Handle; CANOPY_LAYERS],
    center: [f32; 2],
    age: f32,
    life: f32,
    scale: f32,
    move_phase: f32,
    spawn_cursor: u16,
    prune_timer: f32,
}

const EMPTY_COLONY: Colony = Colony {
    active: false,
    phase: PHASE_EMPTY,
    slot: 0,
    palette: 0,
    canopy_goal: 0,
    canopy_count: 0,
    branch_target: 0,
    branch_count: 0,
    group: Handle(0),
    canopies: [Handle(0); CANOPY_LAYERS],
    center: [0.0; 2],
    age: 0.0,
    life: 0.0,
    scale: 0.0,
    move_phase: 0.0,
    spawn_cursor: 0,
    prune_timer: 0.0,
};

pub(crate) trait SlabBackend {
    fn active_handles(&self) -> u32;
    fn reserve_handle(&mut self) -> Option<Handle>;
    fn write_shingle(&mut self, handle: Handle, shingle: Shingle) -> bool;
    fn apply(&mut self, cmd: Cmd);
    fn get_shingle(&self, handle: Handle) -> Option<Shingle>;
}

impl SlabBackend for Scene<'_> {
    fn active_handles(&self) -> u32 {
        self.active_count()
    }

    fn reserve_handle(&mut self) -> Option<Handle> {
        Scene::reserve_handle(self)
    }

    fn write_shingle(&mut self, handle: Handle, shingle: Shingle) -> bool {
        Scene::write_shingle(self, handle, shingle)
    }

    fn apply(&mut self, cmd: Cmd) {
        Scene::apply(self, cmd)
    }

    fn get_shingle(&self, handle: Handle) -> Option<Shingle> {
        self.get(handle).copied()
    }
}

impl<const N: usize> SlabBackend for SlabRing<N> {
    fn active_handles(&self) -> u32 {
        self.active_count()
    }

    fn reserve_handle(&mut self) -> Option<Handle> {
        SlabRing::reserve_handle(self)
    }

    fn write_shingle(&mut self, handle: Handle, shingle: Shingle) -> bool {
        SlabRing::write_shingle(self, handle, shingle)
    }

    fn apply(&mut self, cmd: Cmd) {
        SlabRing::apply(self, cmd)
    }

    fn get_shingle(&self, handle: Handle) -> Option<Shingle> {
        self.current_slice().get(handle.0 as usize).copied()
    }
}

/// Retained shingle-tree generator with an allocation-free slot pool.
pub(crate) struct TreeGenerator {
    world: Handle,
    seed_group: Handle,
    seed_halo: Handle,
    seed_box: Handle,
    colonies: [Colony; COLONY_COUNT],
    nodes: [NodeMeta; TREE_SLAB_CAPACITY],
    free_slots: [u32; TREE_SLAB_CAPACITY],
    free_len: usize,
    rng: Rng,
    width: f32,
    height: f32,
    time: f32,
    frame: u32,
    rotation: u32,
    mutation_cursor: u32,
    grow_cursor: u32,
    live: u32,
    emission_flash: f32,
    initialized: bool,
    pending_resize: Option<[f32; 2]>,
}

impl TreeGenerator {
    pub(crate) fn new(width: f32, height: f32) -> Self {
        Self {
            world: Handle(0),
            seed_group: Handle(0),
            seed_halo: Handle(0),
            seed_box: Handle(0),
            colonies: [EMPTY_COLONY; COLONY_COUNT],
            nodes: [EMPTY_NODE; TREE_SLAB_CAPACITY],
            free_slots: [0; TREE_SLAB_CAPACITY],
            free_len: 0,
            rng: Rng::new(0x5A17_7EE5),
            width: positive_extent(width),
            height: positive_extent(height),
            time: 0.0,
            frame: 0,
            rotation: 0,
            mutation_cursor: 0,
            grow_cursor: 0,
            live: 0,
            emission_flash: 0.0,
            initialized: false,
            pending_resize: None,
        }
    }

    pub(crate) fn live_count(&self) -> u32 {
        self.live
    }

    pub(crate) fn time_sec(&self) -> f32 {
        self.time
    }

    pub(crate) fn set_viewport(&mut self, width: f32, height: f32) {
        self.pending_resize = Some([positive_extent(width), positive_extent(height)]);
    }

    pub(crate) fn apply_pending_resize<B: SlabBackend>(&mut self, backend: &mut B) {
        if let Some([width, height]) = self.pending_resize.take() {
            self.width = width;
            self.height = height;
            if self.initialized {
                self.write_world_transform(backend);
            }
        }
    }

    /// Build the seed box and the first ten colony roots. Safe to call more
    /// than once; the first successful call wins.
    pub(crate) fn ensure_initialized<B: SlabBackend>(&mut self, backend: &mut B) {
        if self.initialized {
            return;
        }
        let Some(world) = self.write_new(
            backend,
            Shingle::group(0.0, 0.0, 0.0, 1.0, 1.0, NO_PARENT),
            NodeMeta::new(NODE_GROUP, u8::MAX, 0, NO_PARENT, 0, 0.0, 0.0),
        ) else {
            return;
        };
        self.world = world;

        let Some(seed_group) = self.write_new(
            backend,
            Shingle::group(0.0, 0.0, 0.9, 1.0, 1.0, world.0),
            NodeMeta::new(NODE_GROUP, u8::MAX, 0, world.0, 1, 0.0, 0.0),
        ) else {
            return;
        };
        self.seed_group = seed_group;

        let Some(seed_halo) = self.write_new(
            backend,
            Shingle::rect(-40.0, -40.0, 0.01, 80.0, 80.0, rgba(255, 202, 92, 26), seed_group.0),
            NodeMeta::new(NODE_CANOPY, u8::MAX, 0, seed_group.0, 2, -40.0, -40.0),
        ) else {
            return;
        };
        self.seed_halo = seed_halo;

        let Some(seed_box) = self.write_new(
            backend,
            Shingle::rect(-16.0, -16.0, 0.05, 32.0, 32.0, rgba(255, 208, 104, 245), seed_group.0),
            NodeMeta::new(NODE_CANOPY, u8::MAX, 0, seed_group.0, 3, -16.0, -16.0),
        ) else {
            return;
        };
        self.seed_box = seed_box;

        self.initialized = true;
        self.write_world_transform(backend);
        for colony in 0..COLONY_COUNT {
            let _ = self.spawn_colony(backend, colony as u8);
        }
    }

    pub(crate) fn step<B: SlabBackend>(&mut self, backend: &mut B, dt_sec: f32) {
        if !self.initialized {
            self.ensure_initialized(backend);
        }
        if !self.initialized {
            return;
        }
        self.apply_pending_resize(backend);
        if !(dt_sec > 0.0) {
            return;
        }
        let dt = if dt_sec > 0.1 { 0.1 } else { dt_sec };
        self.time += dt;
        self.frame = self.frame.wrapping_add(1);
        if self.emission_flash > 0.0 {
            self.emission_flash -= dt * 2.2;
            if self.emission_flash < 0.0 {
                self.emission_flash = 0.0;
            }
        }

        self.animate_seed(backend);
        self.update_colonies(backend, dt);
        self.grow_and_prune(backend, dt);
        self.mutate_visible_nodes(backend);
    }

    fn write_world_transform<B: SlabBackend>(&mut self, backend: &mut B) {
        let fit = fit_scale(self.width, self.height);
        backend.apply(Cmd::SetOrigin(
            self.world,
            [self.width * 0.5, self.height * 0.5, 0.0],
        ));
        backend.apply(Cmd::SetScale(self.world, [fit, fit]));
    }

    fn alloc_handle<B: SlabBackend>(&mut self, backend: &mut B) -> Option<Handle> {
        if self.free_len > 0 {
            self.free_len -= 1;
            return Some(Handle(self.free_slots[self.free_len]));
        }
        if backend.active_handles() as usize >= TREE_SLAB_CAPACITY {
            return None;
        }
        let handle = backend.reserve_handle()?;
        ((handle.0 as usize) < TREE_SLAB_CAPACITY).then_some(handle)
    }

    fn write_new<B: SlabBackend>(
        &mut self,
        backend: &mut B,
        shingle: Shingle,
        meta: NodeMeta,
    ) -> Option<Handle> {
        let handle = self.alloc_handle(backend)?;
        let idx = handle.0 as usize;
        if idx >= TREE_SLAB_CAPACITY || !backend.write_shingle(handle, shingle) {
            return None;
        }
        self.nodes[idx] = meta;
        self.live = self.live.saturating_add(1);
        Some(handle)
    }

    fn release_handle<B: SlabBackend>(&mut self, backend: &mut B, handle: Handle) {
        let idx = handle.0 as usize;
        if idx >= TREE_SLAB_CAPACITY || self.nodes[idx].kind == NODE_FREE {
            return;
        }
        self.nodes[idx] = EMPTY_NODE;
        backend.apply(Cmd::Hide(handle));
        if self.free_len < self.free_slots.len() {
            self.free_slots[self.free_len] = handle.0;
            self.free_len += 1;
        }
        self.live = self.live.saturating_sub(1);
    }

    fn animate_seed<B: SlabBackend>(&mut self, backend: &mut B) {
        let pulse = 1.0 + 0.10 * triangle(self.time * 0.55) + 0.18 * self.emission_flash;
        backend.apply(Cmd::SetScale(self.seed_group, [pulse, pulse]));
        let shift = triangle(self.time * 0.31) * 3.0;
        backend.apply(Cmd::SetOrigin(self.seed_group, [shift, 0.0, 0.9]));
        let halo = (24.0
            + 14.0 * (0.5 + 0.5 * triangle(self.time * 1.10))
            + 22.0 * self.emission_flash) as u8;
        backend.apply(Cmd::SetColor(self.seed_halo, rgba(255, 202, 92, halo)));
        let core = (232.0
            + 18.0 * (0.5 + 0.5 * triangle(self.time * 1.70))
            + 8.0 * self.emission_flash) as u8;
        backend.apply(Cmd::SetColor(self.seed_box, rgba(255, 208, 104, core)));
    }

    fn update_colonies<B: SlabBackend>(&mut self, backend: &mut B, dt: f32) {
        for colony_index in 0..COLONY_COUNT {
            let mut colony = self.colonies[colony_index];
            if !colony.active {
                if colony.phase == PHASE_EMPTY {
                    let _ = self.spawn_colony(backend, colony_index as u8);
                }
                continue;
            }

            match colony.phase {
                PHASE_GROWING => {
                    colony.age += dt;
                    let raw = clamp01(colony.age / COLONY_GROW_TIME);
                    let t = smoothstep(raw);
                    colony.scale = 0.05 + 0.95 * t;
                    backend.apply(Cmd::SetOrigin(
                        colony.group,
                        [colony.center[0] * t, colony.center[1] * t, 0.02],
                    ));
                    backend.apply(Cmd::SetScale(colony.group, [colony.scale, colony.scale]));
                    if raw >= 1.0 {
                        colony.phase = PHASE_ALIVE;
                        colony.age = 0.0;
                        colony.scale = 1.0;
                    }
                }
                PHASE_ALIVE => {
                    colony.age += dt;
                    let phase = self.time * 0.27 + colony.move_phase;
                    let sway_x = triangle(phase) * 11.0;
                    let sway_y = triangle(phase * 0.79 + 1.3) * 7.0;
                    let pulse = 1.0 + 0.045 * triangle(self.time * 0.41 + colony.move_phase * 0.7);
                    backend.apply(Cmd::SetOrigin(
                        colony.group,
                        [colony.center[0] + sway_x, colony.center[1] + sway_y, 0.02],
                    ));
                    backend.apply(Cmd::SetScale(colony.group, [pulse, pulse]));
                    colony.scale = pulse;
                    if colony.age >= colony.life {
                        colony.phase = PHASE_DYING;
                        colony.age = 0.0;
                    }
                }
                PHASE_DYING => {
                    colony.age += dt;
                    let t = clamp01(colony.age / COLONY_DIE_TIME);
                    let shrink = 0.04 + 0.96 * (1.0 - smoothstep(t)) * colony.scale;
                    backend.apply(Cmd::SetScale(colony.group, [shrink, shrink]));
                    if t >= 1.0 {
                        self.remove_colony(backend, colony_index as u8);
                        continue;
                    }
                }
                _ => {}
            }
            self.colonies[colony_index] = colony;
        }
    }

    fn spawn_colony<B: SlabBackend>(&mut self, backend: &mut B, colony_index: u8) -> bool {
        let mut used = [false; COLONY_COUNT];
        for colony in &self.colonies {
            if colony.active || colony.phase != PHASE_EMPTY {
                let slot = colony.slot as usize;
                if slot < COLONY_COUNT {
                    used[slot] = true;
                }
            }
        }
        let mut candidates = [0u8; COLONY_COUNT];
        let mut candidate_count = 0usize;
        for (slot, in_use) in used.iter().enumerate() {
            if !*in_use {
                candidates[candidate_count] = slot as u8;
                candidate_count += 1;
            }
        }
        let slot = if candidate_count > 0 {
            candidates[self.rng.index(candidate_count)]
        } else {
            self.rng.index(COLONY_COUNT) as u8
        };

        let column = (slot as usize) % 5;
        let row = (slot as usize) / 5;
        let center = [
            (column as f32 - 2.0) * 176.0 + self.rng.range(-38.0, 38.0),
            if row == 0 { -122.0 } else { 122.0 } + self.rng.range(-22.0, 22.0),
        ];
        let palette = ((self.rng.index(PALETTES.len()) as u8) + colony_index) & 7;
        let seed = self.rng.next_u32();
        let canopy_goal = 16 + self.rng.index(3) as u8;
        let branch_target = 20 + self.rng.index(11) as u16;
        let life = self.rng.range(15.0, 30.0);
        let move_phase = self.rng.range(0.0, 40.0);

        let Some(group) = self.write_new(
            backend,
            Shingle::group(0.0, 0.0, 0.02, 0.05, 0.05, self.world.0),
            NodeMeta::new(NODE_GROUP, colony_index, 0, self.world.0, seed, center[0], center[1]),
        ) else {
            return false;
        };
        self.emission_flash = 1.0;

        let root_x = -39.0;
        let root_y = -26.0;
        let Some(root) = self.write_new(
            backend,
            Shingle {
                origin: [root_x, root_y, 0.42],
                parent: group.0,
                diag: [78.0, 52.0],
                scale: [0.60, 0.60],
                color: branch_color(palette, 1, seed),
                uv_min: [0, 0],
                uv_size: [0, 0],
                kind_flags: 0,
                atlas_page: 0,
                _reserved: [0, 0, 1.0f32.to_bits()],
            },
            NodeMeta::new(
                NODE_BRANCH_GROWING,
                colony_index,
                1,
                group.0,
                seed ^ 0x9E37_79B9,
                root_x,
                root_y,
            ),
        ) else {
            self.release_handle(backend, group);
            return false;
        };

        self.colonies[colony_index as usize] = Colony {
            active: true,
            phase: PHASE_GROWING,
            slot,
            palette,
            canopy_goal,
            canopy_count: 0,
            branch_target,
            branch_count: 1,
            group,
            canopies: [Handle(0); CANOPY_LAYERS],
            center,
            age: 0.0,
            life,
            scale: 0.08,
            move_phase,
            spawn_cursor: root.0 as u16,
            prune_timer: 0.0,
        };
        true
    }

    fn remove_colony<B: SlabBackend>(&mut self, backend: &mut B, colony_index: u8) {
        for idx in 0..TREE_SLAB_CAPACITY {
            if self.nodes[idx].kind != NODE_FREE && self.nodes[idx].colony == colony_index {
                self.release_handle(backend, Handle(idx as u32));
            }
        }
        let mut colony = self.colonies[colony_index as usize];
        colony.active = false;
        colony.phase = PHASE_EMPTY;
        colony.canopy_count = 0;
        colony.branch_count = 0;
        colony.canopies = [Handle(0); CANOPY_LAYERS];
        self.colonies[colony_index as usize] = colony;
    }

    fn spawn_canopy<B: SlabBackend>(&mut self, backend: &mut B, colony_index: u8) -> bool {
        let mut colony = self.colonies[colony_index as usize];
        if !colony.active
            || colony.phase == PHASE_DYING
            || colony.canopy_count >= colony.canopy_goal
            || colony.canopy_count as usize >= CANOPY_LAYERS
        {
            return false;
        }

        let layer = colony.canopy_count as usize;
        let direction = DIRECTIONS[self.rng.index(DIRECTIONS.len())];
        let radius = self.rng.range(16.0, 126.0);
        let width = self.rng.range(150.0, 260.0);
        let height = self.rng.range(86.0, 166.0);
        let x = direction[0] * radius + self.rng.range(-28.0, 28.0) - width * 0.5;
        let y = direction[1] * radius + self.rng.range(-20.0, 20.0) - height * 0.5;
        let scale = self.rng.range(0.68, 0.96);
        let seed = self.rng.next_u32();
        let z = 0.01 + layer as f32 * 0.0006;
        let handle = self.write_new(
            backend,
            Shingle {
                origin: [x, y, z],
                parent: colony.group.0,
                diag: [width, height],
                scale: [scale, scale],
                color: canopy_color(colony.palette, seed, 0.0),
                uv_min: [0, 0],
                uv_size: [0, 0],
                kind_flags: 0,
                atlas_page: 0,
                _reserved: [0, 0, 1.0f32.to_bits()],
            },
            NodeMeta::new(NODE_CANOPY, colony_index, 0, colony.group.0, seed, x, y),
        );
        let Some(handle) = handle else {
            return false;
        };

        colony.canopies[layer] = handle;
        colony.canopy_count += 1;
        self.colonies[colony_index as usize] = colony;
        true
    }

    fn spawn_branch<B: SlabBackend>(&mut self, backend: &mut B, colony_index: u8) -> bool {
        let mut colony = self.colonies[colony_index as usize];
        if !colony.active || colony.phase == PHASE_DYING || colony.branch_count >= colony.branch_target {
            return false;
        }

        let start = colony.spawn_cursor as usize % TREE_SLAB_CAPACITY;
        let mut parent_index = usize::MAX;
        for step in 0..TREE_SLAB_CAPACITY {
            let idx = (start + step) % TREE_SLAB_CAPACITY;
            let node = self.nodes[idx];
            let branchable = node.kind == NODE_BRANCH_GROWING || node.kind == NODE_BRANCH_ALIVE;
            if branchable
                && node.colony == colony_index
                && node.depth < MAX_BRANCH_DEPTH
                && node.children < MAX_CHILDREN
            {
                parent_index = idx;
                break;
            }
        }
        if parent_index == usize::MAX {
            return false;
        }
        let Some(parent_shingle) = backend.get_shingle(Handle(parent_index as u32)) else {
            return false;
        };

        let depth = self.nodes[parent_index].depth.saturating_add(1);
        if depth == 0 || depth > MAX_BRANCH_DEPTH {
            return false;
        }
        let base = BRANCH_SIZES[(depth - 1) as usize];
        let width = base[0] * self.rng.range(0.88, 1.12);
        let height = base[1] * self.rng.range(0.88, 1.12);
        let parent_width = if parent_shingle.diag[0] > 0.0 {
            parent_shingle.diag[0]
        } else {
            78.0
        };
        let parent_height = if parent_shingle.diag[1] > 0.0 {
            parent_shingle.diag[1]
        } else {
            52.0
        };
        let lateral = self.rng.range(-0.34, 0.34);
        let (x, y) = match self.rng.index(4) {
            0 => (-width * 0.82, parent_height * lateral - height * 0.5),
            1 => (
                parent_width - width * 0.18,
                parent_height * lateral - height * 0.5,
            ),
            2 => (
                parent_width * lateral - width * 0.5,
                -height * 0.82,
            ),
            _ => (
                parent_width * lateral - width * 0.5,
                parent_height - height * 0.18,
            ),
        };
        let seed = self.rng.next_u32();
        let handle = self.write_new(
            backend,
            Shingle {
                origin: [x, y, 0.35 + depth as f32 * 0.04],
                parent: parent_index as u32,
                diag: [width, height],
                scale: [0.55, 0.55],
                color: branch_color(colony.palette, depth, seed),
                uv_min: [0, 0],
                uv_size: [0, 0],
                kind_flags: 0,
                atlas_page: 0,
                _reserved: [0, 0, 1.0f32.to_bits()],
            },
            NodeMeta::new(
                NODE_BRANCH_GROWING,
                colony_index,
                depth,
                parent_index as u32,
                seed,
                x,
                y,
            ),
        );
        let Some(handle) = handle else {
            return false;
        };

        self.nodes[parent_index].children = self.nodes[parent_index].children.saturating_add(1);
        colony.branch_count = colony.branch_count.saturating_add(1);
        colony.spawn_cursor = ((parent_index + 1) % TREE_SLAB_CAPACITY) as u16;
        self.colonies[colony_index as usize] = colony;
        let _ = handle;
        true
    }

    fn grow_and_prune<B: SlabBackend>(&mut self, backend: &mut B, dt: f32) {
        let mut spawn_left = SPAWN_PER_FRAME;
        self.rotation = self.rotation.wrapping_add(1);
        for pass in 0..3 {
            for offset in 0..COLONY_COUNT {
                if spawn_left == 0 {
                    break;
                }
                let colony_index = (self.rotation as usize + offset + pass * 3) % COLONY_COUNT;
                let colony = self.colonies[colony_index];
                if !colony.active || colony.phase == PHASE_DYING {
                    continue;
                }
                let spawned = if colony.canopy_count < colony.canopy_goal {
                    self.spawn_canopy(backend, colony_index as u8)
                } else if colony.branch_count < colony.branch_target {
                    self.spawn_branch(backend, colony_index as u8)
                } else {
                    false
                };
                if spawned {
                    spawn_left -= 1;
                }
            }
        }

        let mut updated = 0usize;
        let mut cursor = self.grow_cursor as usize % TREE_SLAB_CAPACITY;
        for _ in 0..TREE_SLAB_CAPACITY {
            if updated >= GROW_UPDATES_PER_FRAME {
                break;
            }
            let idx = cursor;
            cursor = (cursor + 1) % TREE_SLAB_CAPACITY;
            let mut node = self.nodes[idx];
            if node.kind == NODE_BRANCH_GROWING {
                node.age += dt;
                let t = clamp01(node.age / BRANCH_GROW_TIME);
                let scale = 0.45 + 0.55 * smoothstep(t);
                backend.apply(Cmd::SetScale(Handle(idx as u32), [scale, scale]));
                if t >= 1.0 {
                    node.kind = NODE_BRANCH_ALIVE;
                    node.age = 0.0;
                }
                self.nodes[idx] = node;
                updated += 1;
            } else if node.kind == NODE_BRANCH_DYING {
                node.age += dt;
                let t = clamp01(node.age / BRANCH_SHRINK_TIME);
                let scale = 0.03 + 0.97 * (1.0 - smoothstep(t));
                backend.apply(Cmd::SetScale(Handle(idx as u32), [scale, scale]));
                if t >= 1.0 {
                    let parent = node.parent;
                    let colony = node.colony;
                    self.release_handle(backend, Handle(idx as u32));
                    if (parent as usize) < TREE_SLAB_CAPACITY {
                        let parent_node = &mut self.nodes[parent as usize];
                        if parent_node.children > 0 {
                            parent_node.children -= 1;
                        }
                    }
                    if (colony as usize) < COLONY_COUNT
                        && self.colonies[colony as usize].active
                        && self.colonies[colony as usize].branch_count > 0
                    {
                        self.colonies[colony as usize].branch_count -= 1;
                    }
                }
                updated += 1;
            }
        }
        self.grow_cursor = cursor as u32;

        for colony_index in 0..COLONY_COUNT {
            if !self.colonies[colony_index].active
                || self.colonies[colony_index].phase == PHASE_DYING
            {
                continue;
            }
            self.colonies[colony_index].prune_timer += dt;
            if self.colonies[colony_index].prune_timer >= PRUNE_INTERVAL
                && self.colonies[colony_index].branch_count > 8
            {
                self.colonies[colony_index].prune_timer = 0.0;
                let _ = self.prune_leaf(colony_index as u8);
            }
        }
    }

    fn prune_leaf(&mut self, colony_index: u8) -> bool {
        let start = self.rng.index(TREE_SLAB_CAPACITY);
        for offset in 0..TREE_SLAB_CAPACITY {
            let idx = (start + offset) % TREE_SLAB_CAPACITY;
            let mut node = self.nodes[idx];
            if node.kind == NODE_BRANCH_ALIVE
                && node.colony == colony_index
                && node.depth >= 2
                && node.children == 0
            {
                node.kind = NODE_BRANCH_DYING;
                node.age = 0.0;
                self.nodes[idx] = node;
                return true;
            }
        }
        false
    }

    fn mutate_visible_nodes<B: SlabBackend>(&mut self, backend: &mut B) {
        let mut updated = 0usize;
        let mut cursor = self.mutation_cursor as usize % TREE_SLAB_CAPACITY;
        for _ in 0..TREE_SLAB_CAPACITY {
            if updated >= MUTATIONS_PER_FRAME {
                break;
            }
            let idx = cursor;
            cursor = (cursor + 1) % TREE_SLAB_CAPACITY;
            let node = self.nodes[idx];
            let colony_index = node.colony as usize;
            if colony_index >= COLONY_COUNT || !self.colonies[colony_index].active {
                continue;
            }
            let palette = self.colonies[colony_index].palette;
            let handle = Handle(idx as u32);
            match node.kind {
                NODE_CANOPY => {
                    let seed_phase = (node.seed & 0x3FF) as f32 * 0.01;
                    let phase = self.time * (0.21 + (node.seed % 5) as f32 * 0.035) + seed_phase;
                    let dx = triangle(phase) * 13.0;
                    let dy = triangle(phase * 0.77 + 1.3) * 8.0;
                    let z = 0.01 + ((node.seed >> 4) & 7) as f32 * 0.0005;
                    backend.apply(Cmd::SetOrigin(
                        handle,
                        [node.base_x + dx, node.base_y + dy, z],
                    ));
                    let scale = 0.82 + 0.18 * triangle(phase * 0.61 + 0.4);
                    backend.apply(Cmd::SetScale(handle, [scale, scale]));
                    if (self.frame.wrapping_add(idx as u32) & 3) == 0 {
                        backend.apply(Cmd::SetColor(
                            handle,
                            canopy_color(
                                palette,
                                node.seed.wrapping_add(self.frame),
                                triangle(phase * 0.33),
                            ),
                        ));
                    }
                    updated += 1;
                }
                NODE_BRANCH_ALIVE if node.depth >= 2 => {
                    let seed_phase = (node.seed & 0x3FF) as f32 * 0.01;
                    let phase = self.time * (0.31 + (node.seed % 7) as f32 * 0.03) + seed_phase;
                    let dx = triangle(phase) * 2.4;
                    let dy = triangle(phase * 0.83 + 0.9) * 1.8;
                    let z = 0.35 + node.depth as f32 * 0.04;
                    backend.apply(Cmd::SetOrigin(
                        handle,
                        [node.base_x + dx, node.base_y + dy, z],
                    ));
                    let scale = 0.96 + 0.08 * triangle(phase * 0.71);
                    backend.apply(Cmd::SetScale(handle, [scale, scale]));
                    if self.frame.wrapping_add(idx as u32) % 7 == 0 {
                        backend.apply(Cmd::SetColor(
                            handle,
                            branch_color(palette, node.depth, node.seed),
                        ));
                    }
                    updated += 1;
                }
                _ => {}
            }
        }
        self.mutation_cursor = cursor as u32;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generator_grows_full_tree_within_capacity_and_reuses_slots() {
        let mut ring = SlabRing::<TREE_SLAB_CAPACITY>::new();
        let mut tree = TreeGenerator::new(960.0, 540.0);
        assert_eq!(ring.begin_write(u64::MAX), Ok(0));
        tree.ensure_initialized(&mut ring);
        assert!(tree.live_count() >= 20);
        ring.commit_submitted(1);

        let mut peak_live = tree.live_count();
        let mut saw_reuse = false;
        for step in 0..500 {
            let retired = u64::MAX;
            assert_eq!(ring.begin_write(retired), Ok((step + 1) % 2));
            tree.step(&mut ring, 0.1);
            peak_live = peak_live.max(tree.live_count());
            saw_reuse |= ring.active_count() > tree.live_count();
            assert!(tree.live_count() <= 494, "live={}", tree.live_count());
            assert!(ring.active_count() as usize <= TREE_SLAB_CAPACITY);
            ring.commit_submitted((step + 2) as u64);
        }
        assert!(peak_live >= 200, "peak_live={peak_live}");
        assert!(saw_reuse, "released colony slots were not reused");
        assert!(ring.active_count() <= 494, "active={}", ring.active_count());
        assert!(tree.free_len < TREE_SLAB_CAPACITY);
    }
}
