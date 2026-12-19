// Bounded SIMD16 FLUX.2 compute kernels (`flux_q8_matmul_dp4a` and
// `flux_conv3x3_f16`) dispatched on the private Codec compute PPGTT over
// pinned tenant VVideoMem pages. Both reuse `DirectRcsLane::Codec`,
// `FLUX_FLASH_ATTN_ARENA_GPU`, and the `LZ4_ACTIVE` lane lock.

include!(
    "../../../../crates/trueos-shader/gpgpu/kernels/artifacts/adls/cpp/flux_q8_matmul_dp4a.contract.rs"
);
embedded_compute_artifact!(
    FLUX_Q8_MATMUL_DP4A_BIN,
    FLUX_Q8_MATMUL_DP4A_SPV,
    FLUX_Q8_MATMUL_DP4A_BIN_STORAGE,
    "../../../../crates/trueos-shader/gpgpu/kernels/artifacts/adls/cpp/flux_q8_matmul_dp4a.bin"
);

include!(
    "../../../../crates/trueos-shader/gpgpu/kernels/artifacts/adls/cpp/flux_conv3x3_f16.contract.rs"
);
embedded_compute_artifact!(
    FLUX_CONV3X3_F16_BIN,
    FLUX_CONV3X3_F16_SPV,
    FLUX_CONV3X3_F16_BIN_STORAGE,
    "../../../../crates/trueos-shader/gpgpu/kernels/artifacts/adls/cpp/flux_conv3x3_f16.bin"
);

const FLUX_Q8_MATMUL_DP4A_RPLS_CONTRACT: GpgpuKernelAbiContract = GpgpuKernelAbiContract {
    target: FLUX_FLASH_ATTN_F32_RPLS_TARGET,
    ..FLUX_Q8_MATMUL_DP4A_ADLS_CPP_ABI_CONTRACT
};
const FLUX_CONV3X3_F16_RPLS_CONTRACT: GpgpuKernelAbiContract = GpgpuKernelAbiContract {
    target: FLUX_FLASH_ATTN_F32_RPLS_TARGET,
    ..FLUX_CONV3X3_F16_ADLS_CPP_ABI_CONTRACT
};

const FLUX_Q8_MATMUL_DP4A_ADLS_ARTIFACT: GpgpuKernelArtifact = GpgpuKernelArtifact::contracted(
    "flux_q8_matmul_dp4a",
    FLUX_Q8_MATMUL_DP4A_BIN,
    FLUX_Q8_MATMUL_DP4A_SPV,
    &FLUX_Q8_MATMUL_DP4A_ADLS_CPP_ABI_CONTRACT,
);
const FLUX_Q8_MATMUL_DP4A_RPLS_ARTIFACT: GpgpuKernelArtifact = GpgpuKernelArtifact::contracted(
    "flux_q8_matmul_dp4a",
    FLUX_Q8_MATMUL_DP4A_BIN,
    FLUX_Q8_MATMUL_DP4A_SPV,
    &FLUX_Q8_MATMUL_DP4A_RPLS_CONTRACT,
);
const FLUX_CONV3X3_F16_ADLS_ARTIFACT: GpgpuKernelArtifact = GpgpuKernelArtifact::contracted(
    "flux_conv3x3_f16",
    FLUX_CONV3X3_F16_BIN,
    FLUX_CONV3X3_F16_SPV,
    &FLUX_CONV3X3_F16_ADLS_CPP_ABI_CONTRACT,
);
const FLUX_CONV3X3_F16_RPLS_ARTIFACT: GpgpuKernelArtifact = GpgpuKernelArtifact::contracted(
    "flux_conv3x3_f16",
    FLUX_CONV3X3_F16_BIN,
    FLUX_CONV3X3_F16_SPV,
    &FLUX_CONV3X3_F16_RPLS_CONTRACT,
);

const FLUX_Q8_MATMUL_KERNEL_GPU: u64 = 0x0D42_0000;
const FLUX_CONV3X3_KERNEL_GPU: u64 = 0x0D44_0000;

const _: () = assert!(
    FLUX_FLASH_ATTN_KERNEL_GPU + FLUX_FLASH_ATTN_F32_BIN.len().next_multiple_of(4096) as u64
        <= FLUX_Q8_MATMUL_KERNEL_GPU
);
const _: () = assert!(
    FLUX_Q8_MATMUL_KERNEL_GPU + FLUX_Q8_MATMUL_DP4A_BIN.len().next_multiple_of(4096) as u64
        <= FLUX_CONV3X3_KERNEL_GPU
);
const _: () = assert!(
    FLUX_CONV3X3_KERNEL_GPU + FLUX_CONV3X3_F16_BIN.len().next_multiple_of(4096) as u64
        <= FLUX_FLASH_ATTN_ARENA_GPU
);

#[derive(Clone, Copy)]
struct FluxComputeResources {
    state: DirectRcsState,
    upload: UploadedKernelArtifact,
}
unsafe impl Send for FluxComputeResources {}
unsafe impl Sync for FluxComputeResources {}

static FLUX_Q8_MATMUL_RES: Mutex<Option<FluxComputeResources>> = Mutex::new(None);
static FLUX_CONV3X3_RES: Mutex<Option<FluxComputeResources>> = Mutex::new(None);

fn select_artifact(
    dev: super::Dev,
    adls: GpgpuKernelArtifact,
    rpls: GpgpuKernelArtifact,
) -> Option<GpgpuKernelArtifact> {
    if adls.target_policy.supports(dev.device_id, dev.revision_id) {
        Some(adls)
    } else if rpls.target_policy.supports(dev.device_id, dev.revision_id) {
        Some(rpls)
    } else {
        None
    }
}

fn ensure_flux_compute_resources(
    dev: super::Dev,
    slot: &Mutex<Option<FluxComputeResources>>,
    adls: GpgpuKernelArtifact,
    rpls: GpgpuKernelArtifact,
    gpu_va: u64,
    label: &'static str,
) -> Option<FluxComputeResources> {
    if let Some(res) = *slot.lock() {
        return Some(res);
    }
    let artifact = select_artifact(dev, adls, rpls)?;
    let state = codec_rcs_state_once()?;
    let upload = upload_ppgtt_resident_artifact(dev, artifact, gpu_va)?;
    if !direct_rcs_forcewake(dev)
        || !direct_rcs_map_state(dev, state)
        || !direct_rcs_init_ppgtt(state)
        || !direct_rcs_map_ppgtt_kernel(state, upload.gpu, upload.phys, upload.mapped_bytes)
    {
        quarantine_direct_rcs_lane(DirectRcsLane::Codec, label);
        return None;
    }
    let res = FluxComputeResources { state, upload };
    *slot.lock() = Some(res);
    crate::log_info!(
        target: "gpgpu";
        "intel/gpgpu: {label} ready=1 device=0x{:04X}:0x{:02X} gpu_va=0x{:X}\n",
        dev.device_id,
        dev.revision_id,
        gpu_va
    );
    Some(res)
}

fn submit_and_wait_flux_codec_op(
    dev: super::Dev,
    state: DirectRcsState,
    admission: &mut Lz4Admission,
    marker_slot: usize,
    marker: u32,
    timeout_label: &'static str,
    save_timeout_label: &'static str,
) -> Result<(), i32> {
    let admission_started = direct_rcs_now_tick();
    loop {
        match direct_rcs_submit_batch_on_lane_state(dev, state, DirectRcsLane::Codec) {
            DirectRcsSubmissionState::Submitted => {
                admission.inflight = true;
                break;
            }
            DirectRcsSubmissionState::Ambiguous => {
                admission.inflight = true;
                return Err(-5);
            }
            DirectRcsSubmissionState::Rejected => {
                if CODEC_RCS_CONTEXT_QUARANTINED.load(Ordering::Acquire)
                    || direct_rcs_elapsed_ms_since(admission_started) > 2000
                {
                    return Err(-16);
                }
                core::hint::spin_loop();
            }
        }
    }

    let started = direct_rcs_now_tick();
    loop {
        let observed = direct_rcs_read_result_slot(state, marker_slot);
        let proof = direct_rcs_retirement_proof_on_lane(
            state,
            DirectRcsLane::Codec,
            observed == marker,
        );
        if proof.complete() {
            complete_direct_rcs_submission_on_lane(DirectRcsLane::Codec);
            admission.inflight = false;
            return Ok(());
        }
        if direct_rcs_elapsed_ms_since(started) > 2000 {
            quarantine_direct_rcs_lane(
                DirectRcsLane::Codec,
                if proof.marker_observed {
                    save_timeout_label
                } else {
                    timeout_label
                },
            );
            admission.inflight = false;
            return Err(-32);
        }
        core::hint::spin_loop();
    }
}

fn acquire_codec_lane() -> Result<Lz4Admission, i32> {
    let wait_started = direct_rcs_now_tick();
    while LZ4_ACTIVE
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        if direct_rcs_elapsed_ms_since(wait_started) > 2000 {
            return Err(-16);
        }
        core::hint::spin_loop();
    }
    Ok(Lz4Admission { inflight: false })
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn dispatch_flux_q8_matmul_dp4a_pages(
    pages: &[u64],
    tiles_offset: usize,
    lhs_offset: usize,
    out_offset: usize,
    m: u32,
    kb: u32,
    n: u32,
) -> Result<(), i32> {
    if m == 0 || kb == 0 || n == 0 || (n & 15) != 0 || pages.is_empty() {
        return Err(-22);
    }
    let arena_bytes = pages.len().checked_mul(4096).ok_or(-22)?;
    if arena_bytes > FLUX_FLASH_ATTN_MAX_ARENA_BYTES {
        return Err(-22);
    }
    if (tiles_offset | lhs_offset | out_offset) & 63 != 0 {
        return Err(-22);
    }
    let n_tiles = (n / 16) as usize;
    let tiles_bytes = n_tiles
        .checked_mul(kb as usize)
        .and_then(|v| v.checked_mul(544))
        .ok_or(-22)?;
    let lhs_bytes = (m as usize)
        .checked_mul(kb as usize)
        .and_then(|v| v.checked_mul(40))
        .ok_or(-22)?;
    let out_bytes = (m as usize)
        .checked_mul(n as usize)
        .and_then(|v| v.checked_mul(4))
        .ok_or(-22)?;
    let tiles_end = tiles_offset.checked_add(tiles_bytes).ok_or(-22)?;
    let lhs_end = lhs_offset.checked_add(lhs_bytes).ok_or(-22)?;
    let out_end = out_offset.checked_add(out_bytes).ok_or(-22)?;
    if tiles_end > arena_bytes || lhs_end > arena_bytes || out_end > arena_bytes {
        return Err(-22);
    }
    if (tiles_offset < out_end && out_offset < tiles_end)
        || (lhs_offset < out_end && out_offset < lhs_end)
    {
        return Err(-22);
    }

    let dev = super::claimed_device().ok_or(-19)?;
    if select_artifact(
        dev,
        FLUX_Q8_MATMUL_DP4A_ADLS_ARTIFACT,
        FLUX_Q8_MATMUL_DP4A_RPLS_ARTIFACT,
    )
    .is_none()
    {
        return Err(-95);
    }
    if CODEC_RCS_CONTEXT_QUARANTINED.load(Ordering::Acquire)
        || CODEC_RCS_GGTT_MAPPING.get().copied() == Some(false)
    {
        return Err(-19);
    }
    let mut admission = acquire_codec_lane()?;
    let resources = ensure_flux_compute_resources(
        dev,
        &FLUX_Q8_MATMUL_RES,
        FLUX_Q8_MATMUL_DP4A_ADLS_ARTIFACT,
        FLUX_Q8_MATMUL_DP4A_RPLS_ARTIFACT,
        FLUX_Q8_MATMUL_KERNEL_GPU,
        "flux-q8-matmul-dp4a",
    )
    .ok_or(-5)?;
    if CODEC_RCS_GGTT_MAPPING.get().copied() != Some(true) {
        return Err(-19);
    }
    if !direct_rcs_forcewake(dev)
        || !direct_rcs_map_ppgtt_kernel_pages_and_publish(
            resources.state,
            FLUX_FLASH_ATTN_ARENA_GPU,
            pages,
        )
    {
        return Err(-5);
    }
    if !encode_flux_q8_matmul_batch(
        resources,
        tiles_offset,
        lhs_offset,
        out_offset,
        tiles_bytes,
        lhs_bytes,
        out_bytes,
        m,
        kb,
        n,
    ) {
        return Err(-22);
    }
    submit_and_wait_flux_codec_op(
        dev,
        resources.state,
        &mut admission,
        FLUX_Q8_POST_MARKER_SLOT,
        FLUX_Q8_POST_MARKER,
        "flux-q8-marker-timeout",
        "flux-q8-context-save-timeout",
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn dispatch_flux_conv3x3_f16_pages(
    pages: &[u64],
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
    if c_in == 0 || c_out == 0 || h == 0 || w == 0 || pages.is_empty() {
        return Err(-22);
    }
    let arena_bytes = pages.len().checked_mul(4096).ok_or(-22)?;
    if arena_bytes > FLUX_FLASH_ATTN_MAX_ARENA_BYTES {
        return Err(-22);
    }
    if (inp_offset | weights_offset | bias_offset | out_offset) & 63 != 0 {
        return Err(-22);
    }
    let spatial = (h as usize).checked_mul(w as usize).ok_or(-22)?;
    let inp_bytes = (c_in as usize)
        .checked_mul(spatial)
        .and_then(|v| v.checked_mul(2))
        .ok_or(-22)?;
    let weights_bytes = (c_out as usize)
        .checked_mul(c_in as usize)
        .and_then(|v| v.checked_mul(18))
        .ok_or(-22)?;
    let bias_bytes = if has_bias != 0 {
        (c_out as usize).checked_mul(4).ok_or(-22)?
    } else {
        4
    };
    let out_bytes = (c_out as usize)
        .checked_mul(spatial)
        .and_then(|v| v.checked_mul(4))
        .ok_or(-22)?;
    let inp_end = inp_offset.checked_add(inp_bytes).ok_or(-22)?;
    let weights_end = weights_offset.checked_add(weights_bytes).ok_or(-22)?;
    let bias_end = bias_offset.checked_add(bias_bytes).ok_or(-22)?;
    let out_end = out_offset.checked_add(out_bytes).ok_or(-22)?;
    if inp_end > arena_bytes
        || weights_end > arena_bytes
        || bias_end > arena_bytes
        || out_end > arena_bytes
    {
        return Err(-22);
    }
    if (inp_offset < out_end && out_offset < inp_end)
        || (weights_offset < out_end && out_offset < weights_end)
        || (has_bias != 0 && bias_offset < out_end && out_offset < bias_end)
    {
        return Err(-22);
    }

    let dev = super::claimed_device().ok_or(-19)?;
    if select_artifact(
        dev,
        FLUX_CONV3X3_F16_ADLS_ARTIFACT,
        FLUX_CONV3X3_F16_RPLS_ARTIFACT,
    )
    .is_none()
    {
        return Err(-95);
    }
    if CODEC_RCS_CONTEXT_QUARANTINED.load(Ordering::Acquire)
        || CODEC_RCS_GGTT_MAPPING.get().copied() == Some(false)
    {
        return Err(-19);
    }
    let mut admission = acquire_codec_lane()?;
    let resources = ensure_flux_compute_resources(
        dev,
        &FLUX_CONV3X3_RES,
        FLUX_CONV3X3_F16_ADLS_ARTIFACT,
        FLUX_CONV3X3_F16_RPLS_ARTIFACT,
        FLUX_CONV3X3_KERNEL_GPU,
        "flux-conv3x3-f16",
    )
    .ok_or(-5)?;
    if CODEC_RCS_GGTT_MAPPING.get().copied() != Some(true) {
        return Err(-19);
    }
    if !direct_rcs_forcewake(dev)
        || !direct_rcs_map_ppgtt_kernel_pages_and_publish(
            resources.state,
            FLUX_FLASH_ATTN_ARENA_GPU,
            pages,
        )
    {
        return Err(-5);
    }
    if !encode_flux_conv3x3_batch(
        resources,
        inp_offset,
        weights_offset,
        bias_offset,
        out_offset,
        inp_bytes,
        weights_bytes,
        bias_bytes,
        out_bytes,
        c_in,
        c_out,
        h,
        w,
        has_bias,
    ) {
        return Err(-22);
    }
    submit_and_wait_flux_codec_op(
        dev,
        resources.state,
        &mut admission,
        FLUX_CONV_POST_MARKER_SLOT,
        FLUX_CONV_POST_MARKER,
        "flux-conv3x3-marker-timeout",
        "flux-conv3x3-context-save-timeout",
    )
}

#[derive(Clone, Copy)]
struct InflightFluxBatch {
    state: DirectRcsState,
    dev: super::Dev,
    owner_tag: u64,
    seq: u64,
    marker: u32,
    start_tick: u64,
    gt_boost: Option<super::gt_state::Gen12TransientGtBoostLease>,
}

struct TransientGtBoostGuard {
    dev: super::Dev,
    lease: Option<super::gt_state::Gen12TransientGtBoostLease>,
}

impl Drop for TransientGtBoostGuard {
    fn drop(&mut self) {
        if let Some(lease) = self.lease.take() {
            super::gt_state::release_transient_gt_boost(self.dev, lease);
        }
    }
}
unsafe impl Send for InflightFluxBatch {}

static FLUX_BATCH_SEQ: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(1);
static INFLIGHT_FLUX_BATCH: Mutex<Option<InflightFluxBatch>> = Mutex::new(None);

fn validate_flux_desc(
    raw: &v::vgpu::FluxComputeDescV1,
    arena_bytes: usize,
) -> Result<ValidatedFluxDesc, i32> {
    if raw.flags != 0 || raw.reserved != 0 {
        return Err(-22);
    }
    let off0 = usize::try_from(raw.off0).map_err(|_| -22)?;
    let off1 = usize::try_from(raw.off1).map_err(|_| -22)?;
    let off2 = usize::try_from(raw.off2).map_err(|_| -22)?;
    let off3 = usize::try_from(raw.off3).map_err(|_| -22)?;
    match raw.op {
        v::vgpu::FLUX_COMPUTE_OP_FLASH_ATTN_F32 => {
            if raw.p3 != 0 || raw.p4 != 0 {
                return Err(-22);
            }
            let (heads, seq_len, scale_bits) = (raw.p0, raw.p1, raw.p2);
            let scale = f32::from_bits(scale_bits);
            if heads == 0
                || heads > FLUX_FLASH_ATTN_MAX_HEADS
                || seq_len == 0
                || seq_len > FLUX_FLASH_ATTN_MAX_SEQ_LEN
                || !scale.is_finite()
                || ((off0 | off1 | off2 | off3) & 63) != 0
            {
                return Err(-22);
            }
            let q_per_grp = FLUX_FLASH_ATTN_Q_TRIPLES_PER_GROUP.saturating_mul(3);
            if seq_len.div_ceil(q_per_grp).saturating_mul(heads) > 4096 {
                return Err(-22);
            }
            let elems = (heads as usize)
                .checked_mul(seq_len as usize)
                .and_then(|v| v.checked_mul(FLUX_FLASH_ATTN_HEAD_DIM))
                .ok_or(-22)?;
            let in_bytes = elems.checked_mul(2).ok_or(-22)?;
            let out_bytes = elems.checked_mul(4).ok_or(-22)?;
            let q_end = off0.checked_add(in_bytes).ok_or(-22)?;
            let k_end = off1.checked_add(in_bytes).ok_or(-22)?;
            let v_end = off2.checked_add(in_bytes).ok_or(-22)?;
            let o_end = off3.checked_add(out_bytes).ok_or(-22)?;
            if q_end > arena_bytes || k_end > arena_bytes || v_end > arena_bytes || o_end > arena_bytes {
                return Err(-22);
            }
            if (off0 < o_end && off3 < q_end)
                || (off1 < o_end && off3 < k_end)
                || (off2 < o_end && off3 < v_end)
            {
                return Err(-22);
            }
            Ok(ValidatedFluxDesc {
                op: raw.op,
                offs: [off0, off1, off2, off3],
                bytes: [in_bytes, in_bytes, in_bytes, out_bytes],
                p0: heads,
                p1: seq_len,
                p2: scale_bits,
                p3: 0,
                p4: 0,
            })
        }
        v::vgpu::FLUX_COMPUTE_OP_Q8_MATMUL_DP4A => {
            if off3 != 0 || raw.p3 != 0 || raw.p4 != 0 {
                return Err(-22);
            }
            let (m, kb, n) = (raw.p0, raw.p1, raw.p2);
            if m == 0 || kb == 0 || n == 0 || (n & 15) != 0 || ((off0 | off1 | off2) & 63) != 0 {
                return Err(-22);
            }
            let tiles_bytes = ((n / 16) as usize)
                .checked_mul(kb as usize)
                .and_then(|v| v.checked_mul(544))
                .ok_or(-22)?;
            let lhs_bytes = (m as usize)
                .checked_mul(kb as usize)
                .and_then(|v| v.checked_mul(40))
                .ok_or(-22)?;
            let out_bytes = (m as usize)
                .checked_mul(n as usize)
                .and_then(|v| v.checked_mul(4))
                .ok_or(-22)?;
            let t_end = off0.checked_add(tiles_bytes).ok_or(-22)?;
            let l_end = off1.checked_add(lhs_bytes).ok_or(-22)?;
            let o_end = off2.checked_add(out_bytes).ok_or(-22)?;
            if t_end > arena_bytes || l_end > arena_bytes || o_end > arena_bytes {
                return Err(-22);
            }
            if (off0 < o_end && off2 < t_end) || (off1 < o_end && off2 < l_end) {
                return Err(-22);
            }
            Ok(ValidatedFluxDesc {
                op: raw.op,
                offs: [off0, off1, off2, 0],
                bytes: [tiles_bytes, lhs_bytes, out_bytes, 0],
                p0: m,
                p1: kb,
                p2: n,
                p3: 0,
                p4: 0,
            })
        }
        v::vgpu::FLUX_COMPUTE_OP_CONV3X3_F16 => {
            let (c_in, c_out, h, w, has_bias) = (raw.p0, raw.p1, raw.p2, raw.p3, raw.p4);
            if c_in == 0 || c_out == 0 || h == 0 || w == 0 || ((off0 | off1 | off2 | off3) & 63) != 0 {
                return Err(-22);
            }
            let spatial = (h as usize).checked_mul(w as usize).ok_or(-22)?;
            let inp_bytes = (c_in as usize)
                .checked_mul(spatial)
                .and_then(|v| v.checked_mul(2))
                .ok_or(-22)?;
            let weights_bytes = (c_out as usize)
                .checked_mul(c_in as usize)
                .and_then(|v| v.checked_mul(18))
                .ok_or(-22)?;
            let bias_bytes = if has_bias != 0 {
                (c_out as usize).checked_mul(4).ok_or(-22)?
            } else {
                4
            };
            let out_bytes = (c_out as usize)
                .checked_mul(spatial)
                .and_then(|v| v.checked_mul(4))
                .ok_or(-22)?;
            let i_end = off0.checked_add(inp_bytes).ok_or(-22)?;
            let w_end = off1.checked_add(weights_bytes).ok_or(-22)?;
            let b_end = off2.checked_add(bias_bytes).ok_or(-22)?;
            let o_end = off3.checked_add(out_bytes).ok_or(-22)?;
            if i_end > arena_bytes || w_end > arena_bytes || b_end > arena_bytes || o_end > arena_bytes {
                return Err(-22);
            }
            if (off0 < o_end && off3 < i_end)
                || (off1 < o_end && off3 < w_end)
                || (has_bias != 0 && off2 < o_end && off3 < b_end)
            {
                return Err(-22);
            }
            Ok(ValidatedFluxDesc {
                op: raw.op,
                offs: [off0, off1, off2, off3],
                bytes: [inp_bytes, weights_bytes, bias_bytes, out_bytes],
                p0: c_in,
                p1: c_out,
                p2: h,
                p3: w,
                p4: u32::from(has_bias != 0),
            })
        }
        _ => Err(-22),
    }
}

pub(crate) fn flux_batch_submit_pages(
    owner_tag: u64,
    pages: &[u64],
    descs_raw: &[v::vgpu::FluxComputeDescV1],
    flags: u32,
) -> Result<u64, i32> {
    if flags != 0
        || pages.is_empty()
        || descs_raw.is_empty()
        || descs_raw.len() > FLUX_BATCH_MAX_DESCS
    {
        return Err(-22);
    }
    let arena_bytes = pages.len().checked_mul(4096).ok_or(-22)?;
    if arena_bytes > FLUX_FLASH_ATTN_MAX_ARENA_BYTES {
        return Err(-22);
    }

    let mut validated = [ValidatedFluxDesc {
        op: 0,
        offs: [0; 4],
        bytes: [0; 4],
        p0: 0,
        p1: 0,
        p2: 0,
        p3: 0,
        p4: 0,
    }; FLUX_BATCH_MAX_DESCS];
    let mut need_attn = false;
    let mut need_q8 = false;
    let mut need_conv = false;
    for (i, raw) in descs_raw.iter().enumerate() {
        let v = validate_flux_desc(raw, arena_bytes)?;
        match v.op {
            v::vgpu::FLUX_COMPUTE_OP_FLASH_ATTN_F32 => need_attn = true,
            v::vgpu::FLUX_COMPUTE_OP_Q8_MATMUL_DP4A => need_q8 = true,
            v::vgpu::FLUX_COMPUTE_OP_CONV3X3_F16 => need_conv = true,
            _ => return Err(-22),
        }
        validated[i] = v;
    }

    let dev = super::claimed_device().ok_or(-19)?;
    if need_attn && select_flux_flash_attn_artifact(dev).is_none() {
        return Err(-95);
    }
    if need_q8
        && select_artifact(
            dev,
            FLUX_Q8_MATMUL_DP4A_ADLS_ARTIFACT,
            FLUX_Q8_MATMUL_DP4A_RPLS_ARTIFACT,
        )
        .is_none()
    {
        return Err(-95);
    }
    if need_conv
        && select_artifact(
            dev,
            FLUX_CONV3X3_F16_ADLS_ARTIFACT,
            FLUX_CONV3X3_F16_RPLS_ARTIFACT,
        )
        .is_none()
    {
        return Err(-95);
    }
    if CODEC_RCS_CONTEXT_QUARANTINED.load(Ordering::Acquire)
        || CODEC_RCS_GGTT_MAPPING.get().copied() == Some(false)
    {
        return Err(-19);
    }
    if INFLIGHT_FLUX_BATCH.lock().is_some() {
        return Err(-16);
    }
    // Non-blocking acquire: never spin inside ring 0.
    if LZ4_ACTIVE
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return Err(-16);
    }
    let mut admission = Lz4Admission { inflight: false };

    let mut state_opt: Option<DirectRcsState> = None;
    let mut attn_gpu = 0u64;
    let mut q8_gpu = 0u64;
    let mut conv_gpu = 0u64;
    if need_attn {
        let res = flux_flash_attn_resources(dev).ok_or(-5)?;
        state_opt = Some(res.state);
        attn_gpu = res.upload.gpu;
    }
    if need_q8 {
        let res = ensure_flux_compute_resources(
            dev,
            &FLUX_Q8_MATMUL_RES,
            FLUX_Q8_MATMUL_DP4A_ADLS_ARTIFACT,
            FLUX_Q8_MATMUL_DP4A_RPLS_ARTIFACT,
            FLUX_Q8_MATMUL_KERNEL_GPU,
            "flux-q8-matmul-dp4a",
        )
        .ok_or(-5)?;
        state_opt = Some(res.state);
        q8_gpu = res.upload.gpu;
    }
    if need_conv {
        let res = ensure_flux_compute_resources(
            dev,
            &FLUX_CONV3X3_RES,
            FLUX_CONV3X3_F16_ADLS_ARTIFACT,
            FLUX_CONV3X3_F16_RPLS_ARTIFACT,
            FLUX_CONV3X3_KERNEL_GPU,
            "flux-conv3x3-f16",
        )
        .ok_or(-5)?;
        state_opt = Some(res.state);
        conv_gpu = res.upload.gpu;
    }
    let state = state_opt.ok_or(-5)?;
    if CODEC_RCS_GGTT_MAPPING.get().copied() != Some(true) {
        return Err(-19);
    }
    if !direct_rcs_forcewake(dev)
        || !direct_rcs_map_ppgtt_kernel_pages_and_publish(
            state,
            FLUX_FLASH_ATTN_ARENA_GPU,
            pages,
        )
    {
        return Err(-5);
    }

    let seq = FLUX_BATCH_SEQ.fetch_add(1, Ordering::Relaxed);
    let marker = 0x4642_0000u32 | ((seq as u32) & 0xFFFF);
    if !encode_flux_batch(
        state,
        attn_gpu,
        q8_gpu,
        conv_gpu,
        &validated[..descs_raw.len()],
        marker,
    ) {
        return Err(-22);
    }

    let mut gt_boost = TransientGtBoostGuard {
        dev,
        lease: super::gt_state::acquire_transient_gt_boost(dev),
    };
    match direct_rcs_submit_batch_on_lane_state(dev, state, DirectRcsLane::Codec) {
        DirectRcsSubmissionState::Submitted => {
            *INFLIGHT_FLUX_BATCH.lock() = Some(InflightFluxBatch {
                state,
                dev,
                owner_tag,
                seq,
                marker,
                start_tick: direct_rcs_now_tick(),
                gt_boost: gt_boost.lease.take(),
            });
            // Keep `LZ4_ACTIVE = true` until `flux_batch_poll` retires or times out.
            core::mem::forget(admission);
            Ok(seq)
        }
        DirectRcsSubmissionState::Ambiguous => {
            admission.inflight = true;
            Err(-5)
        }
        DirectRcsSubmissionState::Rejected => Err(-16),
    }
}

pub(crate) fn flux_batch_poll(owner_tag: u64, seq: u64, timeout_ms: u32) -> Result<u32, i32> {
    let entry = {
        let guard = INFLIGHT_FLUX_BATCH.lock();
        match *guard {
            Some(e) if e.owner_tag == owner_tag && e.seq == seq => e,
            Some(_) => return Err(-1),
            None => return Err(-22),
        }
    };
    let observed = direct_rcs_read_result_slot(entry.state, FLUX_BATCH_POST_MARKER_SLOT);
    let proof = direct_rcs_retirement_proof_on_lane(
        entry.state,
        DirectRcsLane::Codec,
        observed == entry.marker,
    );
    if proof.complete() {
        complete_direct_rcs_submission_on_lane(DirectRcsLane::Codec);
        *INFLIGHT_FLUX_BATCH.lock() = None;
        LZ4_ACTIVE.store(false, Ordering::Release);
        if let Some(lease) = entry.gt_boost {
            super::gt_state::release_transient_gt_boost(entry.dev, lease);
        }
        return Ok(v::vgpu::FLUX_BATCH_STATUS_DONE);
    }
    let cap_ms = timeout_ms.clamp(1, v::vgpu::FLUX_BATCH_MAX_TIMEOUT_MS) as u64;
    if direct_rcs_elapsed_ms_since(entry.start_tick) > cap_ms {
        quarantine_direct_rcs_lane(
            DirectRcsLane::Codec,
            if proof.marker_observed {
                "flux-batch-context-save-timeout"
            } else {
                "flux-batch-marker-timeout"
            },
        );
        *INFLIGHT_FLUX_BATCH.lock() = None;
        LZ4_ACTIVE.store(false, Ordering::Release);
        if let Some(lease) = entry.gt_boost {
            super::gt_state::release_transient_gt_boost(entry.dev, lease);
        }
        return Err(-32);
    }
    Ok(v::vgpu::FLUX_BATCH_STATUS_PENDING)
}
