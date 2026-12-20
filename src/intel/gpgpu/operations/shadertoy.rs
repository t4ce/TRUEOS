pub(crate) const SHADERTOY_SHADER_MANDELBOX: u32 = 16;
pub(crate) const SHADERTOY_SHADER_LICO: u32 = 18;
pub(crate) const SHADERTOY_SHADER_BFLY_UNDERLAY: u32 = 19;
pub(crate) const SHADERTOY_SHADER_BFLY_CELESTIAL: u32 = 20;
pub(crate) const LICO_ANALYSIS_WORDS: usize = 128;
pub(crate) const SHADERTOY_SHADER_MANDELBROT: u32 = 1;
pub(crate) const SHADERTOY_SHADER_CUBE_FIELD: u32 = 2;
pub(crate) const SHADERTOY_SHADER_NGUYEN: u32 = 3;
pub(crate) const SHADERTOY_SHADER_PALETTE_GRID: u32 = 4;
pub(crate) const SHADERTOY_SHADER_COSMIC_STRANDS: u32 = 5;
pub(crate) const SHADERTOY_SHADER_PROTEAN_CLOUDS: u32 = 6;
pub(crate) const SHADERTOY_SHADER_SINE_VISUALIZER: u32 = 7;
pub(crate) const SHADERTOY_PARAMS_VERSION: u32 = 1;
pub(crate) const SHADERTOY_FLAG_NATIVE_RESOLUTION: u32 = 1;

/// Pointer-free, host-owned launch state for one reviewed ShaderToy artifact.
/// The Blueprint chooses only a catalog id; executable bytes, surfaces, and
/// addresses remain kernel-owned.
#[derive(Copy, Clone, Debug, Default)]
pub(crate) struct ShaderToyFrameParams {
    pub(crate) version: u32,
    pub(crate) shader_id: u32,
    pub(crate) frame: u32,
    pub(crate) flags: u32,
    pub(crate) time_seconds: f32,
    pub(crate) delta_seconds: f32,
    pub(crate) frame_rate: f32,
    pub(crate) sample_rate: f32,
    pub(crate) mouse_x: f32,
    pub(crate) mouse_y: f32,
    pub(crate) click_x: f32,
    pub(crate) click_y: f32,
    pub(crate) date_year: f32,
    pub(crate) date_month: f32,
    pub(crate) date_day: f32,
    pub(crate) date_seconds: f32,
}

impl ShaderToyFrameParams {
    pub(crate) fn is_valid(self) -> bool {
        self.version == SHADERTOY_PARAMS_VERSION
            && matches!(
                self.shader_id,
                1..=16 | SHADERTOY_SHADER_LICO | SHADERTOY_SHADER_BFLY_UNDERLAY
                    | SHADERTOY_SHADER_BFLY_CELESTIAL
            )
            && (self.flags == 0
                || (self.shader_id == SHADERTOY_SHADER_PROTEAN_CLOUDS
                    && self.flags == SHADERTOY_FLAG_NATIVE_RESOLUTION)
                || (self.shader_id == 14 && self.flags == 2))
            && self.time_seconds.is_finite()
            && self.time_seconds >= 0.0
            && self.delta_seconds.is_finite()
            && self.delta_seconds >= 0.0
            && self.frame_rate.is_finite()
            && self.frame_rate > 0.0
            && self.sample_rate.is_finite()
            && self.sample_rate >= 0.0
            && self.mouse_x.is_finite()
            && self.mouse_y.is_finite()
            && self.click_x.is_finite()
            && self.click_y.is_finite()
            && self.date_year.is_finite()
            && self.date_month.is_finite()
            && self.date_day.is_finite()
            && self.date_seconds.is_finite()
            && (self.shader_id != SHADERTOY_SHADER_BFLY_CELESTIAL
                || bfly_celestial_rect(self).is_some())
    }
}

// Bound each non-preemptible walker independently of window size. This keeps
// a 1440p image from occupying RCS in one long batch, without dropping pixels
// or extending the retirement timeout. Global-ID offsets preserve coordinates.
const SHADERTOY_DISPATCH_MAX_PIXELS: u64 = 128 * 1024;
const SHADERTOY_LIGHT_DISPATCH_MAX_PIXELS: u64 = 1024 * 1024;

fn shadertoy_dispatch_rows(
    shader_id: u32,
    phase: u32,
    width: u32,
    height: u32,
    first_row: u32,
) -> Option<u32> {
    if width == 0 || first_row >= height {
        return None;
    }
    let launched_width = u64::from(width).div_ceil(16) * 16;
    // The cheap effects need fewer submission boundaries. Keep the more
    // expensive procedural kernels in small batches; neither policy scales
    // a single walker with the entire window's pixel count.
    let max_pixels = match (shader_id, phase) {
        (SHADERTOY_SHADER_MANDELBOX, 1) => 16 * 1024,
        (_, 2) => SHADERTOY_LIGHT_DISPATCH_MAX_PIXELS,
        (
            SHADERTOY_SHADER_NGUYEN
            | SHADERTOY_SHADER_PROTEAN_CLOUDS
            | SHADERTOY_SHADER_SINE_VISUALIZER,
            _,
        ) => SHADERTOY_DISPATCH_MAX_PIXELS,
        _ => SHADERTOY_LIGHT_DISPATCH_MAX_PIXELS,
    };
    let rows = max_pixels / launched_width;
    if rows == 0 {
        return None;
    }
    Some((rows.min(u64::from(height - first_row))) as u32)
}

/// Render one reviewed ShaderToy Image pass over a complete trusted UI4 RGBA8
/// allocation. The operation is synchronous through the producer-release
/// marker, matching the other UI4 compute producers.
pub(crate) fn shadertoy_rgba8_surface_full(
    dst: GpgpuRgba8Surface,
    params: ShaderToyFrameParams,
) -> GpgpuRgba8KernelResult {
    if !dst.is_valid() || !params.is_valid() || direct_rcs_context_is_quarantined() {
        return GpgpuRgba8KernelResult::default();
    }
    let Some(plan) = shadertoy_focus_plan(dst.width, dst.height, params) else {
        let mut result = shadertoy_render_pass(dst, params, ShaderToyPass::native(dst));
        if result.ok {
            result.release = Some(gpgpu_rgba8_release(dst));
        }
        return result;
    };
    // One shared scratch allocation; hold ownership across BOTH passes so two
    // Blueprint windows cannot interleave atlas writes and resolve reads.
    let mut cache = SHADERTOY_FOCUS_SCRATCH.lock();
    if cache.quarantined {
        return GpgpuRgba8KernelResult::default();
    }
    let Some(scratch) = cache.surface(plan.width, plan.height) else {
        return GpgpuRgba8KernelResult::default();
    };
    let result = shadertoy_render_focused(dst, scratch, params, plan.focus);
    if !result.ok && result.submitted {
        cache.quarantined = true;
    }
    result
}

fn shadertoy_render_focused(
    dst: GpgpuRgba8Surface,
    scratch: GpgpuRgba8Surface,
    params: ShaderToyFrameParams,
    focus: [f32; 4],
) -> GpgpuRgba8KernelResult {
    let start_tick = direct_rcs_now_tick();
    let pass = ShaderToyPass {
        phase: 1,
        width: dst.width,
        height: dst.height,
        source: scratch,
        focus,
        lico_analysis: None,
        region: None,
    };
    let mut result = shadertoy_render_pass(scratch, params, pass);
    if result.ok {
        result = shadertoy_render_pass(dst, params, ShaderToyPass { phase: 2, ..pass });
        if result.ok {
            result.release = Some(gpgpu_rgba8_release(dst));
        }
    }
    result.submit_ms = direct_rcs_elapsed_ms_since(start_tick);
    result
}

fn shadertoy_render_pass(
    dst: GpgpuRgba8Surface,
    params: ShaderToyFrameParams,
    pass: ShaderToyPass<'_>,
) -> GpgpuRgba8KernelResult {
    let start_tick = direct_rcs_now_tick();
    let region = pass.dispatch_region(dst);
    let mut first_row = region.y as u32;
    let end_row = first_row + region.height;
    let mut timing = (params.shader_id == SHADERTOY_SHADER_LICO && params.frame.is_multiple_of(120))
        .then(ShaderToyDispatchTiming::default);
    while first_row < end_row {
        let Some(rows) = pass.dispatch_rows(dst, params.shader_id, first_row)
        else {
            return GpgpuRgba8KernelResult::default();
        };
        // Each call releases the submit lock after proven retirement. Never
        // read the atlas or publish output while a previous batch is unretired.
        let outcome = submit_shadertoy_rgba8_rows(
            dst,
            params,
            pass,
            first_row,
            rows,
            timing.as_mut(),
        );
        if outcome.observed != SHADERTOY_POST_MARKER {
            return GpgpuRgba8KernelResult {
                ok: false,
                submitted: outcome.submitted,
                marker: outcome.observed,
                submit_ms: direct_rcs_elapsed_ms_since(start_tick),
                release: None,
            };
        }
        first_row += rows;
    }
    if let Some(timing) = timing {
        crate::log_info!(target: "gpgpu";
            "lico visualizer render frame={} extent={}x{} strips={} reused_ppgtt={} lock_wait_us={} prepare_us={} submit_to_retire_us={} total_us={} frame_interval_us={}\n",
            params.frame, dst.width, dst.height, timing.strips, timing.reused_ppgtt,
            timing.lock_wait_us, timing.prepare_us, timing.submit_to_retire_us,
            direct_rcs_elapsed_us_since(start_tick), (params.delta_seconds * 1_000_000.0) as u64,
        );
    }
    GpgpuRgba8KernelResult {
        ok: true,
        submitted: true,
        marker: SHADERTOY_POST_MARKER,
        submit_ms: direct_rcs_elapsed_ms_since(start_tick),
        release: None,
    }
}

#[derive(Default)]
struct ShaderToyDispatchTiming {
    strips: u32,
    reused_ppgtt: u32,
    lock_wait_us: u64,
    prepare_us: u64,
    submit_to_retire_us: u64,
}

struct ShaderToyFocusScratch {
    allocation: Option<GpgpuOwnedRgba8Surface>,
    quarantined: bool,
}

static SHADERTOY_FOCUS_SCRATCH: Mutex<ShaderToyFocusScratch> = Mutex::new(ShaderToyFocusScratch {
    allocation: None,
    quarantined: false,
});

impl ShaderToyFocusScratch {
    fn surface(&mut self, width: u32, height: u32) -> Option<GpgpuRgba8Surface> {
        let pitch = u32::try_from(align_up((width as usize).checked_mul(4)?, 64)?).ok()?;
        let bytes = (pitch as usize).checked_mul(height as usize)?;
        if self
            .allocation
            .as_ref()
            .is_none_or(|a| a.surface().bytes < bytes)
        {
            let mut allocation = allocate_font_instance_rgba8_surface(width, height)?;
            // Shares the unique resource VA allocator, but this resource is
            // mapped only by SystemService, whose retirement owns its teardown.
            allocation.owner = Rgba8SurfaceOwner::SystemService;
            self.allocation = Some(allocation);
        }
        let mut surface = self.allocation.as_ref()?.surface();
        surface.width = width;
        surface.height = height;
        surface.pitch_bytes = pitch;
        surface.is_valid().then_some(surface)
    }
}

#[derive(Clone, Copy)]
struct ShaderToyPpgttCache {
    generation: u64,
    kernel: (u64, u64, usize),
    dst: (u64, u64, usize, bool),
    source: Option<(u64, u64, usize)>,
}

static SHADERTOY_PPGTT_CACHE: Mutex<Option<ShaderToyPpgttCache>> = Mutex::new(None);

fn submit_shadertoy_rgba8_rows(
    dst: GpgpuRgba8Surface,
    params: ShaderToyFrameParams,
    pass: ShaderToyPass<'_>,
    first_row: u32,
    rows: u32,
    mut timing: Option<&mut ShaderToyDispatchTiming>,
) -> DirectRcsDispatchOutcome {
    if !dst.is_valid()
        || !params.is_valid()
        || pass.dispatch_rows(dst, params.shader_id, first_row) != Some(rows)
    {
        return DirectRcsDispatchOutcome::default();
    }
    let lock_started = timing.is_some().then(direct_rcs_now_tick);
    let _guard = DIRECT_RCS_SUBMIT_LOCK.lock();
    let prepare_started = timing.as_deref_mut().zip(lock_started).map(|(timing, start)| {
        timing.lock_wait_us += direct_rcs_elapsed_us_since(start);
        direct_rcs_now_tick()
    });
    let Some(dev) = super::claimed_device() else {
        return DirectRcsDispatchOutcome::default();
    };
    let Some(upload) = upload_shadertoy_kernel(params.shader_id) else {
        return DirectRcsDispatchOutcome::default();
    };
    let Some(state) = direct_rcs_state_once(dev) else {
        return DirectRcsDispatchOutcome::default();
    };

    let forcewake_ok = direct_rcs_forcewake(dev);
    let mapped_ok = forcewake_ok && direct_rcs_map_state(dev, state);
    let kernel_key = (upload.gpu, upload.phys, upload.mapped_bytes);
    let direct_scanout = pass.phase != 1;
    let dst_key = (dst.gpu, dst.phys, dst.bytes, direct_scanout);
    let source_key = match (params.shader_id, pass.phase) {
        (SHADERTOY_SHADER_BFLY_CELESTIAL, _) | (_, 2) => {
            Some((pass.source.gpu, pass.source.phys, pass.source.bytes))
        }
        _ => None,
    };
    let current_gen = DIRECT_RCS_PPGTT_GENERATION.load(Ordering::Relaxed);
    let cached = *SHADERTOY_PPGTT_CACHE.lock();
    let reuse_base = cached.is_some_and(|entry| entry.generation == current_gen);
    let reuse_kernel = reuse_base && cached.is_some_and(|entry| entry.kernel == kernel_key);
    let reuse_dst = reuse_base && cached.is_some_and(|entry| entry.dst == dst_key);
    let reuse_source = reuse_base && cached.is_some_and(|entry| entry.source == source_key);
    let reuse_ppgtt = reuse_base && reuse_kernel && reuse_dst && reuse_source;
    let dst_isolated = !ranges_overlap(dst.gpu, dst.bytes, upload.gpu, upload.mapped_bytes)
        && source_key.is_none_or(|(sg, _, sl)| !ranges_overlap(dst.gpu, dst.bytes, sg, sl));
    let ppgtt_ok = mapped_ok && (reuse_base || direct_rcs_init_ppgtt(state));
    let kernel_ppgtt_ok = ppgtt_ok
        && (reuse_kernel
            || direct_rcs_map_ppgtt_kernel(state, upload.gpu, upload.phys, upload.mapped_bytes));
    let dst_ppgtt_ok = kernel_ppgtt_ok
        && (reuse_dst
            || direct_rcs_map_ppgtt_destination(state, dst.gpu, dst.phys, dst.bytes, direct_scanout));
    let source_ppgtt_ok = dst_ppgtt_ok && match (params.shader_id, pass.phase) {
        (SHADERTOY_SHADER_BFLY_CELESTIAL, _) => reuse_source
            || direct_rcs_map_ppgtt_region_and_publish(
                state,
                pass.source.gpu,
                pass.source.phys,
                pass.source.bytes,
                super::GEN8_PAGE_PRESENT,
            ),
        (_, 2) => reuse_source
            || direct_rcs_map_ppgtt_kernel(
                state,
                pass.source.gpu,
                pass.source.phys,
                pass.source.bytes,
            ),
        _ => true,
    };
    {
        let mut cache = SHADERTOY_PPGTT_CACHE.lock();
        if source_ppgtt_ok {
            if reuse_base && !reuse_dst && !dst_isolated {
                *cache = None;
            } else {
                *cache = Some(ShaderToyPpgttCache {
                    generation: DIRECT_RCS_PPGTT_GENERATION.load(Ordering::Relaxed),
                    kernel: kernel_key,
                    dst: dst_key,
                    source: source_key,
                });
            }
        } else {
            *cache = None;
        }
    }
    let batch_ok = source_ppgtt_ok
        && direct_rcs_encode_shadertoy_batch(state, upload, dst, params, pass, first_row, rows);
    let submit_started = timing.as_deref_mut().zip(prepare_started).map(|(timing, start)| {
        timing.prepare_us += direct_rcs_elapsed_us_since(start);
        direct_rcs_now_tick()
    });
    let submission = if batch_ok {
        direct_rcs_submit_batch_state(dev, state)
    } else {
        DirectRcsSubmissionState::Rejected
    };
    let submitted = submission.may_have_submitted();
    let observed = if submission.can_poll() {
        direct_rcs_poll_result_slot_timeout_ms(
            state,
            SHADERTOY_POST_MARKER_SLOT,
            SHADERTOY_POST_MARKER,
            UI4_COMPUTE_PRODUCER_RETIRE_TIMEOUT_MS,
        )
    } else {
        0
    };
    if let Some((timing, start)) = timing.zip(submit_started) {
        timing.strips += 1;
        timing.reused_ppgtt += u32::from(reuse_ppgtt);
        timing.submit_to_retire_us += direct_rcs_elapsed_us_since(start);
    }
    if observed != SHADERTOY_POST_MARKER {
        if submission.can_poll() {
            quarantine_direct_rcs_context("shadertoy-marker-timeout");
        }
        crate::log_error!(target: "gpgpu";
            "intel/gpgpu: shadertoy failed shader={} forcewake={} mapped={} ppgtt={} kernel={} dst={} source={} phase={} batch={} submitted={} observed=0x{:08X} want=0x{:08X} extent={}x{} first_row={} rows={} pitch={} artifact={} kernel_gpu=0x{:X} dst_gpu=0x{:X}\n",
            params.shader_id,
            forcewake_ok as u8,
            mapped_ok as u8,
            ppgtt_ok as u8,
            kernel_ppgtt_ok as u8,
            dst_ppgtt_ok as u8,
            source_ppgtt_ok as u8,
            pass.phase,
            batch_ok as u8,
            submitted as u8,
            observed,
            SHADERTOY_POST_MARKER,
            dst.width,
            dst.height,
            first_row,
            rows,
            dst.pitch_bytes,
            upload.name,
            upload.gpu,
            dst.gpu,
        );
    }
    DirectRcsDispatchOutcome {
        submitted,
        observed,
    }
}

/// SystemService owns every GPU reference to this atlas. Take its submit lock
/// through exact unmapping before freeing/recycling; a timeout leaks safely.
/// Unlike Font, this lane currently rebuilds its PPGTT at the next submission.
fn retire_shadertoy_scratch_range(surface: GpgpuRgba8Surface) -> bool {
    let _guard = DIRECT_RCS_SUBMIT_LOCK.lock();
    if direct_rcs_context_is_quarantined() || DIRECT_RCS_SUBMIT_RUNTIME.lock().pending.is_some() {
        return false;
    }
    let Some(state) = *DIRECT_RCS_STATE.lock() else {
        return true;
    };
    if !direct_rcs_unmap_ppgtt_region_exact(state, surface.gpu, surface.phys, surface.bytes)
        || !direct_rcs_flush_ppgtt_pte_range(state, surface.gpu, surface.bytes)
    {
        return false;
    }
    core::sync::atomic::fence(Ordering::SeqCst);
    true
}
