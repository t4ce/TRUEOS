// Async 16-slot Render0 submission ring for O1UI5 Shingle Floor.
//
// Each Blueprint submission validates and encodes its complete primary +
// secondary command buffers and state into an independent PPGTT-backed slot
// outside `RENDER_SUBMIT_RUNTIME` and `BROKER`. Enqueue only assigns a
// monotonic timeline point, patches the post-sync `PIPE_CONTROL` QWord
// seqno, and triggers a non-blocking wave pump onto Render0's persistent LRC
// ring. Completion retires asynchronously via the hardware seqno plus exact
// GuC saved-HEAD proof.

use alloc::collections::VecDeque;

const SHINGLE_ASYNC_SLOTS: usize = 16;
const SHINGLE_MAX_WAVE_SLOTS: usize = 8;

const SHINGLE_POOL_HEADER_BYTES: usize = 4096;
const SHINGLE_STATUS_QWORD_OFFSET: usize = 0;
const SHINGLE_CLEAR_VERTEX_OFFSET: usize = 256;
const SHINGLE_CLEAR_TRIANGLE: [[f32; 3]; 3] =
    [[-1.0, -1.0, 1.0], [3.0, -1.0, 1.0], [-1.0, 3.0, 1.0]];

const SHINGLE_PRIMARY_BATCH_OFFSET: usize = 0;
const SHINGLE_PRIMARY_BATCH_BYTES: usize = 4096;
const SHINGLE_CLEAR_SEC_OFFSET: usize = SHINGLE_PRIMARY_BATCH_OFFSET + SHINGLE_PRIMARY_BATCH_BYTES;
const SHINGLE_CLEAR_SEC_BYTES: usize = RESIDENT_SCENE_SECONDARY_BATCH_BYTES;
const SHINGLE_DRAW_SEC_OFFSET: usize = SHINGLE_CLEAR_SEC_OFFSET + SHINGLE_CLEAR_SEC_BYTES;
const SHINGLE_DRAW_SEC_BYTES: usize = RESIDENT_SCENE_SECONDARY_BATCH_BYTES;
const SHINGLE_FRAME_PUSH_OFFSET: usize = SHINGLE_DRAW_SEC_OFFSET + SHINGLE_DRAW_SEC_BYTES;
const SHINGLE_FRAME_PUSH_BYTES: usize = 4096;
const SHINGLE_CLEAR_STATE_OFFSET: usize = SHINGLE_FRAME_PUSH_OFFSET + SHINGLE_FRAME_PUSH_BYTES;
const SHINGLE_CLEAR_STATE_BYTES: usize = 5 * 4096;
const SHINGLE_DRAW_STATE_OFFSET: usize = SHINGLE_CLEAR_STATE_OFFSET + SHINGLE_CLEAR_STATE_BYTES;
const SHINGLE_DRAW_STATE_BYTES: usize = 6 * 4096;
const SHINGLE_SLOT_BYTES: usize = SHINGLE_DRAW_STATE_OFFSET + SHINGLE_DRAW_STATE_BYTES;
const SHINGLE_POOL_BYTES: usize =
    SHINGLE_POOL_HEADER_BYTES + SHINGLE_ASYNC_SLOTS * SHINGLE_SLOT_BYTES;

const SHINGLE_ASYNC_TIMEOUT_NS: u64 = 2_000_000_000;

const _: () = {
    assert!(SHINGLE_CLEAR_VERTEX_OFFSET % 64 == 0);
    assert!(SHINGLE_CLEAR_VERTEX_OFFSET + core::mem::size_of::<[[f32; 3]; 3]>() <= SHINGLE_POOL_HEADER_BYTES);
    assert!(SHINGLE_PRIMARY_BATCH_OFFSET % 64 == 0);
    assert!(SHINGLE_CLEAR_SEC_OFFSET % 64 == 0);
    assert!(SHINGLE_DRAW_SEC_OFFSET % 64 == 0);
    assert!(SHINGLE_FRAME_PUSH_OFFSET % 64 == 0);
    assert!(SHINGLE_FRAME_PUSH_BYTES >= 80);
    assert!(SHINGLE_CLEAR_STATE_OFFSET % 4096 == 0);
    assert!(SHINGLE_DRAW_STATE_OFFSET % 4096 == 0);
    assert!(SHINGLE_SLOT_BYTES % 4096 == 0);
    assert!(SHINGLE_POOL_BYTES % 4096 == 0);
    assert!(SHINGLE_MAX_WAVE_SLOTS * RENDER_RING_ENTRY_BYTES < WARM_RING_BYTES);
};

#[derive(Copy, Clone)]
struct ShingleAsyncPool {
    phys: u64,
    virt: *mut u8,
    gpu_base: u64,
    bytes: usize,
}

unsafe impl Send for ShingleAsyncPool {}
unsafe impl Sync for ShingleAsyncPool {}

impl ShingleAsyncPool {
    #[inline]
    fn status_virt(&self) -> *mut u8 {
        unsafe { self.virt.add(SHINGLE_STATUS_QWORD_OFFSET) }
    }

    #[inline]
    const fn status_gpu(&self) -> u64 {
        self.gpu_base + SHINGLE_STATUS_QWORD_OFFSET as u64
    }

    #[inline]
    const fn clear_vertex_gpu(&self) -> u64 {
        self.gpu_base + SHINGLE_CLEAR_VERTEX_OFFSET as u64
    }

    #[inline]
    fn slot_virt(&self, index: usize) -> *mut u8 {
        debug_assert!(index < SHINGLE_ASYNC_SLOTS);
        unsafe { self.virt.add(SHINGLE_POOL_HEADER_BYTES + index * SHINGLE_SLOT_BYTES) }
    }

    #[inline]
    const fn slot_gpu(&self, index: usize) -> u64 {
        self.gpu_base + (SHINGLE_POOL_HEADER_BYTES + index * SHINGLE_SLOT_BYTES) as u64
    }

    #[inline]
    fn primary_batch_virt(&self, index: usize) -> *mut u8 {
        unsafe { self.slot_virt(index).add(SHINGLE_PRIMARY_BATCH_OFFSET) }
    }

    #[inline]
    const fn primary_batch_gpu(&self, index: usize) -> u64 {
        self.slot_gpu(index) + SHINGLE_PRIMARY_BATCH_OFFSET as u64
    }

    #[inline]
    fn clear_sec_virt(&self, index: usize) -> *mut u8 {
        unsafe { self.slot_virt(index).add(SHINGLE_CLEAR_SEC_OFFSET) }
    }

    #[inline]
    const fn clear_sec_gpu(&self, index: usize) -> u64 {
        self.slot_gpu(index) + SHINGLE_CLEAR_SEC_OFFSET as u64
    }

    #[inline]
    fn draw_sec_virt(&self, index: usize) -> *mut u8 {
        unsafe { self.slot_virt(index).add(SHINGLE_DRAW_SEC_OFFSET) }
    }

    #[inline]
    const fn draw_sec_gpu(&self, index: usize) -> u64 {
        self.slot_gpu(index) + SHINGLE_DRAW_SEC_OFFSET as u64
    }

    #[inline]
    fn frame_push_virt(&self, index: usize) -> *mut u8 {
        unsafe { self.slot_virt(index).add(SHINGLE_FRAME_PUSH_OFFSET) }
    }

    #[inline]
    const fn frame_push_gpu(&self, index: usize) -> u64 {
        self.slot_gpu(index) + SHINGLE_FRAME_PUSH_OFFSET as u64
    }

    #[inline]
    fn clear_state_warm(&self, warm: RenderWarmState, index: usize) -> (RenderWarmState, u64) {
        let offset = SHINGLE_POOL_HEADER_BYTES + index * SHINGLE_SLOT_BYTES + SHINGLE_CLEAR_STATE_OFFSET;
        (
            RenderWarmState {
                draw_state_phys: self.phys + offset as u64,
                draw_state_virt: unsafe { self.virt.add(offset) },
                draw_state_len: SHINGLE_CLEAR_STATE_BYTES,
                ..warm
            },
            self.gpu_base + offset as u64,
        )
    }

    #[inline]
    fn draw_state_warm(&self, warm: RenderWarmState, index: usize) -> (RenderWarmState, u64) {
        let offset = SHINGLE_POOL_HEADER_BYTES + index * SHINGLE_SLOT_BYTES + SHINGLE_DRAW_STATE_OFFSET;
        (
            RenderWarmState {
                draw_state_phys: self.phys + offset as u64,
                draw_state_virt: unsafe { self.virt.add(offset) },
                draw_state_len: SHINGLE_DRAW_STATE_BYTES,
                ..warm
            },
            self.gpu_base + offset as u64,
        )
    }
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
enum ShingleSlotState {
    Free,
    Encoding,
    Queued,
    Submitted,
}

#[derive(Copy, Clone, Debug)]
struct ShingleAsyncSlotMeta {
    state: ShingleSlotState,
    timeline: u64,
}

impl ShingleAsyncSlotMeta {
    const FREE: Self = Self {
        state: ShingleSlotState::Free,
        timeline: 0,
    };
}

#[derive(Copy, Clone)]
struct ShingleAsyncWave {
    submission: crate::gpu::executor::KernelSubmission,
    slot_indices: [usize; SHINGLE_MAX_WAVE_SLOTS],
    slot_count: usize,
    target_tail: usize,
    max_timeline: u64,
    submitted_ns: u64,
}

struct ShingleAsyncRing {
    slots: [ShingleAsyncSlotMeta; SHINGLE_ASYNC_SLOTS],
    queued: VecDeque<usize>,
    active_wave: Option<ShingleAsyncWave>,
    next_timeline: u64,
}

impl ShingleAsyncRing {
    const fn new() -> Self {
        Self {
            slots: [ShingleAsyncSlotMeta::FREE; SHINGLE_ASYNC_SLOTS],
            queued: VecDeque::new(),
            active_wave: None,
            next_timeline: 1,
        }
    }

    fn alloc_free_slot(&mut self) -> Option<usize> {
        let idx = self
            .slots
            .iter()
            .position(|slot| slot.state == ShingleSlotState::Free)?;
        self.slots[idx].state = ShingleSlotState::Encoding;
        self.slots[idx].timeline = 0;
        Some(idx)
    }
}

pub(crate) struct ShingleAsyncSubmission {
    pub(crate) timeline: u64,
    pub(crate) release: ResidentSceneReleaseFence,
    pub(crate) queue_depth: usize,
}

static SHINGLE_ASYNC_POOL: Mutex<Option<ShingleAsyncPool>> = Mutex::new(None);
static SHINGLE_ASYNC_POOL_INIT: Mutex<()> = Mutex::new(());
static SHINGLE_ASYNC_RING: Mutex<ShingleAsyncRing> = Mutex::new(ShingleAsyncRing::new());

static SHINGLE_PIXEL_RETIRED_TIMELINE: AtomicU64 = AtomicU64::new(0);
static SHINGLE_WAVE_RETIRED_TIMELINE: AtomicU64 = AtomicU64::new(0);
static SHINGLE_ACTIVE_COUNT: AtomicU32 = AtomicU32::new(0);
static SHINGLE_WAVE_ACTIVE: AtomicBool = AtomicBool::new(false);
static SHINGLE_ASYNC_QUARANTINED: AtomicBool = AtomicBool::new(false);
static RENDER_PPGTT_MUTATING: AtomicU32 = AtomicU32::new(0);

/// Highest slot whose RT flush + post-sync QWord seqno has been observed in
/// DRAM. Safe for UI4 scanout and per-generation SlabRing reuse without
/// waiting for slower draws later in the same Render0 wave.
#[inline]
pub(crate) fn shingle_async_completed_timeline() -> u64 {
    SHINGLE_PIXEL_RETIRED_TIMELINE.load(Ordering::Acquire)
}

/// Highest slot whose entire Render0 wave has also passed GuC saved-HEAD
/// retirement. Required before recycling batch slots, unmapping PPGTT ranges,
/// or finalizing deferred teardown.
#[inline]
pub(crate) fn shingle_async_wave_retired_timeline() -> u64 {
    SHINGLE_WAVE_RETIRED_TIMELINE.load(Ordering::Acquire)
}

#[inline]
pub(crate) fn shingle_async_has_pending() -> bool {
    SHINGLE_ACTIVE_COUNT.load(Ordering::Acquire) != 0
}

#[inline]
pub(crate) fn shingle_async_is_quarantined() -> bool {
    SHINGLE_ASYNC_QUARANTINED.load(Ordering::Acquire)
}

struct RenderPpgttMutationGuard;

impl RenderPpgttMutationGuard {
    fn acquire() -> Self {
        RENDER_PPGTT_MUTATING.fetch_add(1, Ordering::AcqRel);
        if SHINGLE_WAVE_ACTIVE.load(Ordering::Acquire) {
            let started_ns = crate::chronos::monotonic_nanos();
            while SHINGLE_WAVE_ACTIVE.load(Ordering::Acquire)
                && !SHINGLE_ASYNC_QUARANTINED.load(Ordering::Acquire)
            {
                poll_shingle_async_retire_only();
                if crate::chronos::monotonic_nanos().saturating_sub(started_ns)
                    >= SHINGLE_ASYNC_TIMEOUT_NS
                {
                    break;
                }
                core::hint::spin_loop();
            }
        }
        Self
    }
}

impl Drop for RenderPpgttMutationGuard {
    fn drop(&mut self) {
        RENDER_PPGTT_MUTATING.fetch_sub(1, Ordering::AcqRel);
    }
}

fn ensure_shingle_async_pool(warm: RenderWarmState) -> Result<ShingleAsyncPool, &'static str> {
    if let Some(pool) = *SHINGLE_ASYNC_POOL.lock() {
        return Ok(pool);
    }
    let _init = SHINGLE_ASYNC_POOL_INIT.lock();
    if let Some(pool) = *SHINGLE_ASYNC_POOL.lock() {
        return Ok(pool);
    }
    if render_ppgtt_pml4_phys() == 0 || warm.vertex_len == 0 {
        return Err("shingle-async-ppgtt");
    }
    let Some((phys, virt)) = crate::dma::alloc_ppgtt(SHINGLE_POOL_BYTES, crate::intel::WARM_ALIGN)
    else {
        return Err("shingle-async-pool-alloc");
    };
    unsafe {
        core::ptr::write_bytes(virt, 0, SHINGLE_POOL_BYTES);
        let clear_dst = virt.add(SHINGLE_CLEAR_VERTEX_OFFSET).cast::<[[f32; 3]; 3]>();
        core::ptr::write_volatile(clear_dst, SHINGLE_CLEAR_TRIANGLE);
    }
    crate::intel::dma_flush(virt, SHINGLE_POOL_HEADER_BYTES);
    let Some(gpu_base) = reserve_persistent_render_gpu_va(SHINGLE_POOL_BYTES) else {
        crate::dma::dealloc(virt, SHINGLE_POOL_BYTES);
        return Err("shingle-async-pool-va");
    };
    if !map_render_ppgtt_range(gpu_base, phys, SHINGLE_POOL_BYTES) {
        recycle_persistent_render_gpu_va(gpu_base, SHINGLE_POOL_BYTES);
        crate::dma::dealloc(virt, SHINGLE_POOL_BYTES);
        return Err("shingle-async-pool-map");
    }
    let pool = ShingleAsyncPool {
        phys,
        virt,
        gpu_base,
        bytes: SHINGLE_POOL_BYTES,
    };
    *SHINGLE_ASYNC_POOL.lock() = Some(pool);
    crate::log_info!(
        target: "render";
        "shingle-async: pool online gpu=0x{:X} phys=0x{:X} bytes=0x{:X} slots={} max_wave={} slot_bytes=0x{:X}\n",
        pool.gpu_base,
        pool.phys,
        pool.bytes,
        SHINGLE_ASYNC_SLOTS,
        SHINGLE_MAX_WAVE_SLOTS,
        SHINGLE_SLOT_BYTES,
    );
    Ok(pool)
}

fn read_shingle_status_seqno(pool: ShingleAsyncPool) -> u64 {
    let ptr = pool.status_virt();
    crate::intel::dma_flush(ptr, 8);
    let lo = unsafe { core::ptr::read_volatile(ptr.cast::<u32>()) };
    let hi = unsafe { core::ptr::read_volatile(ptr.add(4).cast::<u32>()) };
    u64::from(lo) | (u64::from(hi) << 32)
}

fn encode_shingle_async_primary(
    batch: &mut [u32],
    clear_sec_gpu: u64,
    draw_sec_gpu: Option<u64>,
    status_gpu: u64,
    result_ggtt_gpu: u64,
) -> Result<(usize, usize), &'static str> {
    if status_gpu & 7 != 0 {
        return Err("shingle-async-status-align");
    }
    let mut cursor = 0usize;
    let secondary_return_gpu =
        result_ggtt_gpu + (RESULT_SLOT_SECONDARY_RETURN_DWORD * core::mem::size_of::<u32>()) as u64;

    let push_word = |batch: &mut [u32], cursor: &mut usize, value: u32| -> Result<(), &'static str> {
        let slot = batch.get_mut(*cursor).ok_or("shingle-async-primary-full")?;
        *slot = value;
        *cursor += 1;
        Ok(())
    };

    let emit_secondary = |batch: &mut [u32], cursor: &mut usize, gpu: u64, secondary_index: usize| -> Result<(), &'static str> {
        push_word(batch, cursor, MI_BATCH_BUFFER_START_GEN8 | MI_BATCH_2ND_LEVEL | MI_BATCH_PPGTT)?;
        push_word(batch, cursor, gpu as u32)?;
        push_word(batch, cursor, (gpu >> 32) as u32)?;
        push_word(batch, cursor, MI_STORE_DATA_IMM_GGTT_DW1)?;
        push_word(batch, cursor, secondary_return_gpu as u32)?;
        push_word(batch, cursor, (secondary_return_gpu >> 32) as u32)?;
        push_word(
            batch,
            cursor,
            RCS_EXEC_RESULT_SECONDARY_RETURN_BASE
                .checked_add(
                    u32::try_from(secondary_index)
                        .map_err(|_| "shingle-async-secondary-index")?
                        .checked_add(1)
                        .ok_or("shingle-async-secondary-index")?,
                )
                .ok_or("shingle-async-secondary-index")?,
        )
    };

    emit_secondary(batch, &mut cursor, clear_sec_gpu, 0)?;
    if let Some(draw_gpu) = draw_sec_gpu {
        emit_secondary(batch, &mut cursor, draw_gpu, 1)?;
    }

    // Release the color target written by the Gen12 3D pixel backend before
    // publishing the monotonic timeline QWord.
    push_word(batch, &mut cursor, PIPE_CONTROL_CMD | PIPE_CONTROL_SCENE_COLOR_RELEASE_HEADER_BITS)?;
    push_word(batch, &mut cursor, PIPE_CONTROL_SCENE_COLOR_RELEASE_BITS)?;
    push_word(batch, &mut cursor, 0)?;
    push_word(batch, &mut cursor, 0)?;
    push_word(batch, &mut cursor, 0)?;
    push_word(batch, &mut cursor, 0)?;

    push_word(batch, &mut cursor, PIPE_CONTROL_CMD)?;
    push_word(batch, &mut cursor, PIPE_CONTROL_SCENE_RELEASE_MARKER_BITS)?;
    push_word(batch, &mut cursor, status_gpu as u32)?;
    push_word(batch, &mut cursor, (status_gpu >> 32) as u32)?;
    let seqno_dword_offset = cursor;
    push_word(batch, &mut cursor, 0)?;
    push_word(batch, &mut cursor, 0)?;
    push_word(batch, &mut cursor, MI_BATCH_BUFFER_END)?;
    push_word(batch, &mut cursor, MI_NOOP)?;

    Ok((cursor * core::mem::size_of::<u32>(), seqno_dword_offset))
}

fn patch_shingle_async_primary_seqno(
    batch: &mut [u32],
    seqno_dword_offset: usize,
    timeline: u64,
) -> Result<(), &'static str> {
    if seqno_dword_offset + 2 > batch.len() {
        return Err("shingle-async-seqno-offset");
    }
    batch[seqno_dword_offset] = timeline as u32;
    batch[seqno_dword_offset + 1] = (timeline >> 32) as u32;
    Ok(())
}

fn encode_shingle_async_slot(
    warm: RenderWarmState,
    pool: ShingleAsyncPool,
    slot_idx: usize,
    slab_gpu_addr: u64,
    frame_push_bytes: &[u8],
    atlas_gpu_addr: u64,
    atlas_byte_len: u32,
    active_count: u32,
    clear_rgba: [u8; 4],
    destination: crate::intel::gpgpu::GpgpuRgba8Surface,
    render_target_gpu: u64,
) -> Result<(usize, usize), &'static str> {
    let frame_push_len = frame_push_bytes.len();
    if frame_push_len != 80 && frame_push_len != 96 {
        return Err("shingle-async-frame-len");
    }
    let target_w = u32::try_from(destination.width).map_err(|_| "shingle-async-width")?;
    let target_h = u32::try_from(destination.height).map_err(|_| "shingle-async-height")?;
    let rt_pitch = u32::try_from(destination.pitch_bytes).map_err(|_| "shingle-async-pitch")?;
    let rt_surface_format =
        if destination.storage_order == crate::intel::gpgpu::GpgpuRgba8StorageOrder::Bgra {
            SURFACE_FORMAT_B8G8R8A8_UNORM
        } else {
            SURFACE_FORMAT_R8G8B8A8_UNORM
        };

    // Copy per-slot immutable FramePush (80 or 96 bytes) so subsequent
    // submissions can overwrite the client's staging tail immediately.
    let frame_push_virt = pool.frame_push_virt(slot_idx);
    unsafe {
        core::ptr::copy_nonoverlapping(frame_push_bytes.as_ptr(), frame_push_virt, frame_push_len);
    }
    crate::intel::dma_flush(frame_push_virt, frame_push_len);

    // Secondary 0: fullscreen clear using immutable CLEAR_TRIANGLE in pool header.
    let (clear_warm, clear_state_gpu) = pool.clear_state_warm(warm, slot_idx);
    let clear_draw = TriangleDrawPrep {
        vue_capture: false,
        fixed_gl: None,
        voxy_headless: false,
        voxy_figure: false,
        microfont_aa: false,
        vertex_count: 3,
        vertex_stride: TRIANGLE_DRAW_VERTEX_STRIDE as u32,
        vertex_buffer_bytes: core::mem::size_of::<[[f32; 3]; 3]>() as u32,
        vertex_format: TriangleVertexFormat::Float3,
        vertex_gpu_addr: pool.clear_vertex_gpu(),
        index_buffer: None,
        indirect_args_gpu_addr: None,
        native: None,
        sampled_texture: None,
        metallic_roughness_texture: None,
        pbr_material: None,
        emissive_factor: [0.0; 3],
        state_gpu_addr: clear_state_gpu,
        rt_gpu_addr: render_target_gpu,
        rt_surface_format,
        rt_samples: 1,
        rt_pitch,
        target_w,
        target_h,
    };
    let clear_pipeline = resident_scene_shader_pipeline(
        ResidentSceneFragmentContract::ConstantRgba,
        false,
        clear_draw.vertex_format,
        clear_draw.vertex_stride,
    )?;
    let clear_shader_layout = upload_triangle_shader_pipeline_at(
        clear_warm,
        clear_pipeline,
        Some(clear_rgba),
        clear_state_gpu,
        false,
    )?;
    let clear_probe_state = write_triangle_probe_state_unflushed(
        clear_warm,
        clear_draw,
        clear_shader_layout,
        TriangleBlendProbeMode::MesaZeroedState,
        BackendProbeMode::MesaLike,
        [0.0, 0.0],
    )?;
    crate::intel::dma_flush(clear_warm.draw_state_virt, clear_probe_state.used_bytes as usize);
    let clear_sec = unsafe {
        core::slice::from_raw_parts_mut(
            pool.clear_sec_virt(slot_idx).cast::<u32>(),
            SHINGLE_CLEAR_SEC_BYTES / core::mem::size_of::<u32>(),
        )
    };
    clear_sec.fill(0);
    let clear_encoded_bytes = encode_triangle_probe_batch(
        "resident-scene",
        &mut clear_sec[RESIDENT_SECONDARY_ENTRY_PREFIX_DWORDS..],
        clear_warm,
        clear_draw,
        TriangleBlendProbeMode::MesaZeroedState,
        None,
        clear_pipeline,
        clear_shader_layout,
        clear_probe_state,
        GPU_VA_RESULT_BASE,
        resident_secondary_marker(RCS_EXEC_RESULT_DRAW_PRE3D, 0)?,
        resident_secondary_marker(RCS_EXEC_RESULT_DRAW_POST3D, 0)?,
        resident_secondary_marker(RCS_EXEC_RESULT_DONE, 0)?,
        TriangleBatchMode::Draw,
        resident_point_width_raw(0),
        resident_line_width_raw(0.0).ok_or("shingle-async-line-width")?,
        false,
        StreamoutProofExperiment::HeaderAndPositionSlots01,
        TRIANGLE_DEFAULT_FRONT_END_CONTRACT,
        [0.0, 0.0],
        BackendProbeMode::MesaLike,
        PostDrawSyncVariant::LightCsNoPostSync,
    )?;
    let clear_sec_bytes = finish_resident_secondary_breadcrumbs(
        clear_sec,
        clear_encoded_bytes,
        0,
        GPU_VA_RESULT_BASE,
        clear_warm.device_id,
    )?;
    crate::intel::dma_flush(pool.clear_sec_virt(slot_idx), clear_sec_bytes);

    // Secondary 1: O1UI5 shingle draw (skipped when active_count == 0).
    let draw_sec_gpu = if active_count > 0 {
        let mut instancing = [TriangleVfInstancingState {
            element_index: 0,
            enabled: false,
            step_rate: 0,
        }; 6];
        for (index, state) in instancing.iter_mut().enumerate() {
            state.element_index = index as u8;
        }
        let (draw_warm, draw_state_gpu) = pool.draw_state_warm(warm, slot_idx);
        let v2 = frame_push_len == 96;
        let draw_contract = if v2 {
            ResidentSceneFragmentContract::ShingleFloorV2 {
                slab_gpu_addr,
                frame_gpu_addr: pool.frame_push_gpu(slot_idx),
                atlas_gpu_addr,
                atlas_byte_len,
                active_count,
            }
        } else {
            ResidentSceneFragmentContract::ShingleFloor {
                slab_gpu_addr,
                frame_gpu_addr: pool.frame_push_gpu(slot_idx),
                active_count,
            }
        };
        let atlas_binding = TriangleStorageBufferBinding {
            gpu_addr: atlas_gpu_addr,
            byte_len: atlas_byte_len,
        };
        let zero_binding = TriangleStorageBufferBinding {
            gpu_addr: 0,
            byte_len: 0,
        };
        let draw = TriangleDrawPrep {
            vue_capture: false,
            fixed_gl: None,
            voxy_headless: false,
            voxy_figure: false,
            microfont_aa: false,
            vertex_count: active_count
                .checked_mul(6)
                .ok_or("shingle-floor-vertex-count")?,
            vertex_stride: 12,
            vertex_buffer_bytes: 0,
            vertex_format: TriangleVertexFormat::Float3,
            vertex_gpu_addr: 0,
            index_buffer: None,
            indirect_args_gpu_addr: None,
            native: Some(TriangleNativeDrawContract {
                operation: if v2 {
                    TriangleNativeDrawOperation::ShingleFloorV2
                } else {
                    TriangleNativeDrawOperation::ShingleFloor
                },
                hardware_admission: ChurnHardwareAdmission::ValidatedProduction,
                double_sided: true,
                front_face_clockwise: false,
                vs_storage_bindings: [
                    TriangleStorageBufferBinding {
                        gpu_addr: slab_gpu_addr,
                        byte_len: active_count.saturating_mul(64).max(64),
                    },
                    TriangleStorageBufferBinding {
                        gpu_addr: pool.frame_push_gpu(slot_idx),
                            byte_len: frame_push_len as u32,
                    },
                        if v2 { atlas_binding } else { zero_binding },
                ],
                vf_sgvs_dw1: SHINGLE_FLOOR_VF_SGVS_VERTEX_ID,
                vf_sgvs_2_dw1: 0,
                vf_sgvs_2_dw2: 0,
                vertex_element_count: 0,
                    vf_component_packing: if v2 {
                        [0x0000_0005, 0, 0, 0]
                    } else {
                        [0x0000_000F, 0, 0, 0]
                    },
                vf_instancing: instancing,
                    ps_storage_binding: if v2 { atlas_binding } else { zero_binding },
            }),
            sampled_texture: None,
            metallic_roughness_texture: None,
            pbr_material: None,
            emissive_factor: [0.0; 3],
            state_gpu_addr: draw_state_gpu,
            rt_gpu_addr: render_target_gpu,
            rt_surface_format,
            rt_samples: 1,
            rt_pitch,
            target_w,
            target_h,
        };
        let draw_pipeline = resident_scene_shader_pipeline(
            draw_contract,
            false,
            draw.vertex_format,
            draw.vertex_stride,
        )?;
        let draw_shader_layout = upload_triangle_shader_pipeline_at(
            draw_warm,
            draw_pipeline,
            scene_ps_accepts_constant_color_specialization(draw_contract, false, false, false)
                .then_some([10, 11, 14, 255]),
            draw_state_gpu,
            false,
        )?;
        // Immediate opaque write-only path: hardware alpha blending directly
        // onto a PAT3-UC scanout target triggers a fullscreen uncached DRAM
        // read-modify-write pass (measured ~27 ms at 1280x1440 / ~39 ms at
        // 2560x1440). OpaqueAlphaToOne forces every drawn shingle pixel's
        // output alpha to 1.0 (255) so translucent shingles cannot punch
        // A < 255 holes into the UI4 Rgba8888Premultiplied scanout frame while
        // keeping the write-only zero-RMW path on PAT3-UC. Future scene
        // blending should target a PAT0-WB/L3 buffer with resolve, or split
        // opaque vs translucent passes.
        let draw_probe_state = write_triangle_probe_state_unflushed(
            draw_warm,
            draw,
            draw_shader_layout,
            TriangleBlendProbeMode::OpaqueAlphaToOne,
            BackendProbeMode::MesaLike,
            [0.0, 0.0],
        )?;
        crate::intel::dma_flush(draw_warm.draw_state_virt, draw_probe_state.used_bytes as usize);
        let draw_sec = unsafe {
            core::slice::from_raw_parts_mut(
                pool.draw_sec_virt(slot_idx).cast::<u32>(),
                SHINGLE_DRAW_SEC_BYTES / core::mem::size_of::<u32>(),
            )
        };
        draw_sec.fill(0);
        let draw_encoded_bytes = encode_triangle_probe_batch(
            "resident-scene",
            &mut draw_sec[RESIDENT_SECONDARY_ENTRY_PREFIX_DWORDS..],
            draw_warm,
            draw,
            TriangleBlendProbeMode::OpaqueAlphaToOne,
            None,
            draw_pipeline,
            draw_shader_layout,
            draw_probe_state,
            GPU_VA_RESULT_BASE,
            resident_secondary_marker(RCS_EXEC_RESULT_DRAW_PRE3D, 1)?,
            resident_secondary_marker(RCS_EXEC_RESULT_DRAW_POST3D, 1)?,
            resident_secondary_marker(RCS_EXEC_RESULT_DONE, 1)?,
            TriangleBatchMode::Draw,
            resident_point_width_raw(0),
            resident_line_width_raw(0.0).ok_or("shingle-async-line-width")?,
            false,
            StreamoutProofExperiment::HeaderAndPositionSlots01,
            TRIANGLE_DEFAULT_FRONT_END_CONTRACT,
            [0.0, 0.0],
            BackendProbeMode::MesaLike,
            PostDrawSyncVariant::LightCsNoPostSync,
        )?;
        let draw_sec_bytes = finish_resident_secondary_breadcrumbs(
            draw_sec,
            draw_encoded_bytes,
            1,
            GPU_VA_RESULT_BASE,
            draw_warm.device_id,
        )?;
        crate::intel::dma_flush(pool.draw_sec_virt(slot_idx), draw_sec_bytes);
        Some(pool.draw_sec_gpu(slot_idx))
    } else {
        None
    };

    // Primary batch: calls Secondary 0 (+ Secondary 1), releases color cache,
    // and writes the monotonic timeline seqno QWord into pool.status_gpu.
    let primary = unsafe {
        core::slice::from_raw_parts_mut(
            pool.primary_batch_virt(slot_idx).cast::<u32>(),
            SHINGLE_PRIMARY_BATCH_BYTES / core::mem::size_of::<u32>(),
        )
    };
    let (primary_bytes, seqno_dword_offset) = encode_shingle_async_primary(
        primary,
        pool.clear_sec_gpu(slot_idx),
        draw_sec_gpu,
        pool.status_gpu(),
        GPU_VA_RESULT_BASE,
    )?;
    crate::intel::dma_flush(pool.primary_batch_virt(slot_idx), primary_bytes);

    Ok((primary_bytes, seqno_dword_offset))
}

fn poll_shingle_wave_locked(
    ring: &mut ShingleAsyncRing,
    dev: crate::intel::Dev,
    warm: RenderWarmState,
    pool: ShingleAsyncPool,
    allow_pump: bool,
) {
    let ring_mask = warm.ring_len as u32 - 1;
    if let Some(wave) = ring.active_wave {
        if SHINGLE_ASYNC_QUARANTINED.load(Ordering::Acquire) {
            return;
        }
        let hw_seqno = read_shingle_status_seqno(pool);
        if hw_seqno != 0 {
            // Advance per-slot pixel retirement immediately as each slot's
            // PIPE_CONTROL flush + QWord seqno lands, even if a later slot in
            // the same wave is still rasterizing.
            SHINGLE_PIXEL_RETIRED_TIMELINE.fetch_max(hw_seqno, Ordering::AcqRel);
        }
        let saved_head = read_gen12_lrc_ring_head(warm) & ring_mask;
        if hw_seqno >= wave.max_timeline && saved_head == wave.target_tail as u32 {
            let _ = crate::gpu::executor::complete_kernel_submission(wave.submission, true);
            if let Some(mut runtime) = RENDER_SUBMIT_RUNTIME.try_lock() {
                runtime.last_saved_head = saved_head;
                runtime.exact_retirements = runtime.exact_retirements.saturating_add(1);
            }
            for &slot_idx in &wave.slot_indices[..wave.slot_count] {
                ring.slots[slot_idx].state = ShingleSlotState::Free;
                ring.slots[slot_idx].timeline = 0;
            }
            SHINGLE_ACTIVE_COUNT.fetch_sub(wave.slot_count as u32, Ordering::AcqRel);
            SHINGLE_PIXEL_RETIRED_TIMELINE.fetch_max(wave.max_timeline, Ordering::AcqRel);
            SHINGLE_WAVE_RETIRED_TIMELINE.fetch_max(wave.max_timeline, Ordering::AcqRel);
            ring.active_wave = None;
            SHINGLE_WAVE_ACTIVE.store(false, Ordering::Release);
        } else if crate::chronos::monotonic_nanos().saturating_sub(wave.submitted_ns)
            >= SHINGLE_ASYNC_TIMEOUT_NS
        {
            crate::log_error!(
                target: "render";
                "shingle-async: wave timeout hw_seqno={} target_timeline={} saved_head={} target_tail={} slots={} acthd=0x{:08X}:0x{:08X} bbaddr=0x{:08X}:0x{:08X} ipeir=0x{:08X} ipehr=0x{:08X} instdone=0x{:08X} fault=0x{:08X} action=quarantine-and-retain\n",
                hw_seqno,
                wave.max_timeline,
                saved_head,
                wave.target_tail,
                wave.slot_count,
                crate::intel::mmio_read(dev, RCS_RING_ACTHD_UDW),
                crate::intel::mmio_read(dev, RCS_RING_ACTHD),
                crate::intel::mmio_read(dev, RCS_RING_BBADDR_UDW),
                crate::intel::mmio_read(dev, RCS_RING_BBADDR),
                crate::intel::mmio_read(dev, RCS_RING_IPEIR),
                crate::intel::mmio_read(dev, RCS_RING_IPEHR),
                crate::intel::mmio_read(dev, RCS_RING_INSTDONE),
                crate::intel::mmio_read(dev, GEN12_RING_FAULT_REG),
            );
            SHINGLE_ASYNC_QUARANTINED.store(true, Ordering::Release);
            let _ = crate::gpu::executor::complete_kernel_submission(wave.submission, false);
            let _ = crate::gpu::vgpu::isolate_kernel_context(crate::gpu::vgpu::KernelClient::Render);
            return;
        } else {
            return;
        }
    }

    if !allow_pump
        || ring.active_wave.is_some()
        || ring.queued.is_empty()
        || SHINGLE_ASYNC_QUARANTINED.load(Ordering::Acquire)
        || RENDER_PPGTT_MUTATING.load(Ordering::Acquire) != 0
        || PRIMARY_PROBE_IN_FLIGHT.load(Ordering::Acquire)
    {
        return;
    }

    let Some(mut runtime) = RENDER_SUBMIT_RUNTIME.try_lock() else {
        return;
    };
    // Re-check after acquiring runtime lock so we never race a PPGTT mutation
    // or synchronous Render0 probe.
    if RENDER_PPGTT_MUTATING.load(Ordering::Acquire) != 0
        || PRIMARY_PROBE_IN_FLIGHT.load(Ordering::Acquire)
    {
        return;
    }
    let old_tail = runtime.ring_tail_bytes;
    if runtime.context_initialized {
        let saved_head = read_gen12_lrc_ring_head(warm) & ring_mask;
        runtime.last_saved_head = saved_head;
        if saved_head != old_tail as u32 {
            return;
        }
    }
    let Some(render_lease) = reserve_warm_render_storage("shingle-async") else {
        return;
    };
    let pml4_phys = render_ppgtt_pml4_phys();
    let Some(ring_ctl) = ring_ctl_value(warm.ring_len) else {
        return;
    };
    if pml4_phys == 0 {
        return;
    }

    let mut slot_indices = [0usize; SHINGLE_MAX_WAVE_SLOTS];
    let mut slot_count = 0usize;
    let mut tail = old_tail;
    let mut max_timeline = 0u64;

    while slot_count < SHINGLE_MAX_WAVE_SLOTS {
        let Some(&front_idx) = ring.queued.front() else {
            break;
        };
        let Some(next_tail) = append_ring_batch_start(
            warm,
            tail,
            pool.primary_batch_gpu(front_idx),
            true,
            GPU_VA_RESULT_BASE,
        ) else {
            break;
        };
        let _ = ring.queued.pop_front();
        tail = next_tail;
        max_timeline = ring.slots[front_idx].timeline;
        slot_indices[slot_count] = front_idx;
        slot_count += 1;
    }
    if slot_count == 0 {
        return;
    }

    let first_registration = !runtime.context_initialized;
    let lrc_ok = if first_registration {
        init_gen12_lrc_context_image(
            warm,
            GPU_VA_RING_BASE as u32,
            tail as u32,
            ring_ctl,
            pml4_phys,
            GPU_VA_CONTEXT_BASE,
        )
    } else {
        write_gen12_lrc_ring_tail(warm, tail as u32)
    };
    if !lrc_ok {
        // Put unsubmitted slots back into the queue in reverse order.
        for &idx in slot_indices[..slot_count].iter().rev() {
            ring.queued.push_front(idx);
        }
        return;
    }

    let (context_desc_lo, context_desc_hi) = build_guc_context_descriptor(GPU_VA_CONTEXT_BASE);
    core::sync::atomic::fence(Ordering::SeqCst);
    let descriptor = crate::gpu::physical::PhysicalContextDescriptor {
        engine: crate::gpu::physical::PhysicalEngineId::RCS0,
        hwlrca_lo: context_desc_lo,
        hwlrca_hi: context_desc_hi,
        gpuvm_root_phys: pml4_phys,
    };
    match render_lease.submit(descriptor) {
        Ok(submission) => {
            runtime.context_initialized = true;
            runtime.ring_tail_bytes = tail;
            runtime.submissions = runtime.submissions.saturating_add(1);
            for &idx in &slot_indices[..slot_count] {
                ring.slots[idx].state = ShingleSlotState::Submitted;
            }
            ring.active_wave = Some(ShingleAsyncWave {
                submission,
                slot_indices,
                slot_count,
                target_tail: tail,
                max_timeline,
                submitted_ns: crate::chronos::monotonic_nanos(),
            });
            SHINGLE_WAVE_ACTIVE.store(true, Ordering::Release);
        }
        Err(error) => {
            crate::log_error!(
                target: "render";
                "shingle-async: guc submit failed error={:?} slots={} max_timeline={} action=quarantine-and-isolate tail_rollback=forbidden\n",
                error,
                slot_count,
                max_timeline,
            );
            SHINGLE_ASYNC_QUARANTINED.store(true, Ordering::Release);
            let _ = crate::gpu::vgpu::isolate_kernel_context(crate::gpu::vgpu::KernelClient::Render);
        }
    }
}

pub(crate) fn poll_and_pump_shingle_async() {
    if !shingle_async_has_pending() || SHINGLE_ASYNC_QUARANTINED.load(Ordering::Acquire) {
        return;
    }
    let Some(pool) = *SHINGLE_ASYNC_POOL.lock() else {
        return;
    };
    let Some(dev) = crate::intel::claimed_device() else {
        return;
    };
    let Some(warm) = warm_state() else {
        return;
    };
    let Some(mut ring) = SHINGLE_ASYNC_RING.try_lock() else {
        return;
    };
    poll_shingle_wave_locked(&mut ring, dev, warm, pool, true);
}

fn poll_shingle_async_retire_only() {
    if !SHINGLE_WAVE_ACTIVE.load(Ordering::Acquire)
        || SHINGLE_ASYNC_QUARANTINED.load(Ordering::Acquire)
    {
        return;
    }
    let Some(pool) = *SHINGLE_ASYNC_POOL.lock() else {
        return;
    };
    let Some(dev) = crate::intel::claimed_device() else {
        return;
    };
    let Some(warm) = warm_state() else {
        return;
    };
    let Some(mut ring) = SHINGLE_ASYNC_RING.try_lock() else {
        return;
    };
    poll_shingle_wave_locked(&mut ring, dev, warm, pool, false);
}

fn submit_shingle_floor_async_inner(
    slab_gpu_addr: u64,
    frame_push_bytes: &[u8],
    atlas_gpu_addr: u64,
    atlas_byte_len: u32,
    active_count: u32,
    clear_rgba: [u8; 4],
    destination: crate::intel::gpgpu::GpgpuRgba8Surface,
) -> Result<ShingleAsyncSubmission, &'static str> {
    if frame_push_bytes.len() != 80 && frame_push_bytes.len() != 96 {
        return Err("shingle-async-frame-len");
    }
    if SHINGLE_ASYNC_QUARANTINED.load(Ordering::Acquire) {
        return Err("render-quarantined");
    }
    if !destination.is_valid() {
        return Err("resident-scene-output-surface-shape");
    }
    let target_width = destination.width as usize;
    let target_height = destination.height as usize;
    if !resident_scene_target_extent_supported(target_width, target_height, true)
        && !active_output_color_extent_supported(destination.width, destination.height)
    {
        return Err("resident-scene-capture-shape");
    }
    let dev = crate::intel::claimed_device().ok_or("no-device")?;
    let warm = warm_state().ok_or("render-boot-not-ready")?;
    if !forcewake_render_acquire(warm) {
        return Err("forcewake");
    }
    if !ensure_smoke_buffers_mapped(dev, warm) {
        return Err("render-map");
    }
    let pool = ensure_shingle_async_pool(warm)?;
    // Map direct UI4 target alias BEFORE taking SHINGLE_ASYNC_RING or
    // RENDER_SUBMIT_RUNTIME to preserve the lock DAG.
    let render_target_gpu = prepare_resident_scene_direct_ui4_target(destination)?;

    // Acquire one free slot (polling once non-blockingly if all 16 are busy).
    let slot_idx = {
        let mut ring = SHINGLE_ASYNC_RING.lock();
        poll_shingle_wave_locked(&mut ring, dev, warm, pool, false);
        if SHINGLE_ASYNC_QUARANTINED.load(Ordering::Acquire) {
            return Err("render-quarantined");
        }
        let Some(idx) = ring.alloc_free_slot() else {
            return Err("render-busy");
        };
        SHINGLE_ACTIVE_COUNT.fetch_add(1, Ordering::AcqRel);
        idx
    };

    // Encode completely lock-free into the reserved slot.
    let encode_res = encode_shingle_async_slot(
        warm,
        pool,
        slot_idx,
        slab_gpu_addr,
        frame_push_bytes,
        atlas_gpu_addr,
        atlas_byte_len,
        active_count,
        clear_rgba,
        destination,
        render_target_gpu,
    );
    let (_primary_bytes, seqno_dword_offset) = match encode_res {
        Ok(encoded) => encoded,
        Err(reason) => {
            let mut ring = SHINGLE_ASYNC_RING.lock();
            ring.slots[slot_idx] = ShingleAsyncSlotMeta::FREE;
            SHINGLE_ACTIVE_COUNT.fetch_sub(1, Ordering::AcqRel);
            return Err(reason);
        }
    };

    // Short enqueue + non-blocking wave pump.
    let (timeline, queue_depth) = {
        let mut ring = SHINGLE_ASYNC_RING.lock();
        if SHINGLE_ASYNC_QUARANTINED.load(Ordering::Acquire) {
            ring.slots[slot_idx] = ShingleAsyncSlotMeta::FREE;
            SHINGLE_ACTIVE_COUNT.fetch_sub(1, Ordering::AcqRel);
            return Err("render-quarantined");
        }
        let timeline = ring.next_timeline;
        ring.next_timeline = ring.next_timeline.wrapping_add(1).max(1);
        let primary = unsafe {
            core::slice::from_raw_parts_mut(
                pool.primary_batch_virt(slot_idx).cast::<u32>(),
                SHINGLE_PRIMARY_BATCH_BYTES / core::mem::size_of::<u32>(),
            )
        };
        if let Err(reason) =
            patch_shingle_async_primary_seqno(primary, seqno_dword_offset, timeline)
        {
            ring.slots[slot_idx] = ShingleAsyncSlotMeta::FREE;
            SHINGLE_ACTIVE_COUNT.fetch_sub(1, Ordering::AcqRel);
            return Err(reason);
        }
        let flush_offset = (seqno_dword_offset * core::mem::size_of::<u32>()) & !63;
        crate::intel::dma_flush(unsafe { pool.primary_batch_virt(slot_idx).add(flush_offset) }, 64);

        ring.slots[slot_idx].state = ShingleSlotState::Queued;
        ring.slots[slot_idx].timeline = timeline;
        ring.queued.push_back(slot_idx);
        let queue_depth = ring.queued.len();
        poll_shingle_wave_locked(&mut ring, dev, warm, pool, true);
        (timeline, queue_depth)
    };

    let release = resident_scene_release_async(destination, timeline);
    Ok(ShingleAsyncSubmission {
        timeline,
        release,
        queue_depth,
    })
}

pub(crate) fn submit_shingle_floor_async(
    slab_gpu_addr: u64,
    frame_push_bytes: &[u8; 80],
    active_count: u32,
    clear_rgba: [u8; 4],
    destination: crate::intel::gpgpu::GpgpuRgba8Surface,
) -> Result<ShingleAsyncSubmission, &'static str> {
    submit_shingle_floor_async_inner(
        slab_gpu_addr,
        frame_push_bytes,
        0,
        0,
        active_count,
        clear_rgba,
        destination,
    )
}

pub(crate) fn submit_shingle_floor_async_v2(
    slab_gpu_addr: u64,
    frame_push_bytes: &[u8; 96],
    atlas_gpu_addr: u64,
    atlas_byte_len: u32,
    active_count: u32,
    clear_rgba: [u8; 4],
    destination: crate::intel::gpgpu::GpgpuRgba8Surface,
) -> Result<ShingleAsyncSubmission, &'static str> {
    submit_shingle_floor_async_inner(
        slab_gpu_addr,
        frame_push_bytes,
        atlas_gpu_addr,
        atlas_byte_len,
        active_count,
        clear_rgba,
        destination,
    )
}

#[cfg(test)]
mod shingle_async_tests {
    use super::*;

    #[test]
    fn slot_pool_layout_is_aligned_and_disjoint() {
        assert_eq!(SHINGLE_ASYNC_SLOTS, 16);
        assert_eq!(SHINGLE_MAX_WAVE_SLOTS, 8);
        assert!(SHINGLE_PRIMARY_BATCH_OFFSET + SHINGLE_PRIMARY_BATCH_BYTES <= SHINGLE_CLEAR_SEC_OFFSET);
        assert!(SHINGLE_CLEAR_SEC_OFFSET + SHINGLE_CLEAR_SEC_BYTES <= SHINGLE_DRAW_SEC_OFFSET);
        assert!(SHINGLE_DRAW_SEC_OFFSET + SHINGLE_DRAW_SEC_BYTES <= SHINGLE_FRAME_PUSH_OFFSET);
        assert!(SHINGLE_FRAME_PUSH_OFFSET + SHINGLE_FRAME_PUSH_BYTES <= SHINGLE_CLEAR_STATE_OFFSET);
        assert!(SHINGLE_CLEAR_STATE_OFFSET + SHINGLE_CLEAR_STATE_BYTES <= SHINGLE_DRAW_STATE_OFFSET);
        assert_eq!(SHINGLE_DRAW_STATE_OFFSET + SHINGLE_DRAW_STATE_BYTES, SHINGLE_SLOT_BYTES);
    }

    #[test]
    fn primary_batch_encodes_and_patches_seqno_qword() {
        let mut batch = [0u32; 128];
        let (bytes, seqno_offset) = encode_shingle_async_primary(
            &mut batch,
            0x2000_1000,
            Some(0x2000_3000),
            0x2000_0000,
            GPU_VA_RESULT_BASE,
        )
        .unwrap();
        assert_eq!(bytes % 4, 0);
        let timeline = 0x0123_4567_89AB_CDEFu64;
        patch_shingle_async_primary_seqno(&mut batch, seqno_offset, timeline).unwrap();
        assert_eq!(batch[seqno_offset], 0x89AB_CDEF);
        assert_eq!(batch[seqno_offset + 1], 0x0123_4567);
        assert_eq!(batch[seqno_offset + 2], MI_BATCH_BUFFER_END);
        assert_eq!(batch[seqno_offset + 3], MI_NOOP);
    }

    #[test]
    fn ring_allocates_all_16_slots_before_busy() {
        let mut ring = ShingleAsyncRing::new();
        for i in 0..SHINGLE_ASYNC_SLOTS {
            assert_eq!(ring.alloc_free_slot(), Some(i));
        }
        assert_eq!(ring.alloc_free_slot(), None);
        ring.slots[3] = ShingleAsyncSlotMeta::FREE;
        assert_eq!(ring.alloc_free_slot(), Some(3));
    }
}
