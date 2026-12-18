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
