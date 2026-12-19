// Bounded cooperative SIMD16 FlashAttention (head_dim = 128, FP16 Q/K/V, FP32 accum)
// dispatched on the private Codec compute PPGTT over pinned tenant VVideoMem pages.
include!(
    "../../../../crates/trueos-shader/gpgpu/kernels/artifacts/adls/cpp/flux_flash_attn_f32.contract.rs"
);
embedded_compute_artifact!(
    FLUX_FLASH_ATTN_F32_BIN,
    FLUX_FLASH_ATTN_F32_SPV,
    FLUX_FLASH_ATTN_F32_BIN_STORAGE,
    "../../../../crates/trueos-shader/gpgpu/kernels/artifacts/adls/cpp/flux_flash_attn_f32.bin"
);

// Both ADL-S (0x4680 r0c, e.g. i5-14500T) and RPL-S (0xA780 r04, e.g. i9-13900K)
// UHD Graphics 770 bake to byte-identical Zebin for this kernel.
const FLUX_FLASH_ATTN_F32_RPLS_TARGET: GpgpuKernelTarget = GpgpuKernelTarget {
    label: "rpls",
    pci_device_ids: &[0xA780],
    revision_min: 0x04,
    revision_max: 0x04,
};
const FLUX_FLASH_ATTN_F32_RPLS_CPP_ABI_CONTRACT: GpgpuKernelAbiContract = GpgpuKernelAbiContract {
    target: FLUX_FLASH_ATTN_F32_RPLS_TARGET,
    ..FLUX_FLASH_ATTN_F32_ADLS_CPP_ABI_CONTRACT
};

const FLUX_FLASH_ATTN_ADLS_ARTIFACT: GpgpuKernelArtifact = GpgpuKernelArtifact::contracted(
    "flux_flash_attn_f32",
    FLUX_FLASH_ATTN_F32_BIN,
    FLUX_FLASH_ATTN_F32_SPV,
    &FLUX_FLASH_ATTN_F32_ADLS_CPP_ABI_CONTRACT,
);
const FLUX_FLASH_ATTN_RPLS_ARTIFACT: GpgpuKernelArtifact = GpgpuKernelArtifact::contracted(
    "flux_flash_attn_f32",
    FLUX_FLASH_ATTN_F32_BIN,
    FLUX_FLASH_ATTN_F32_SPV,
    &FLUX_FLASH_ATTN_F32_RPLS_CPP_ABI_CONTRACT,
);

const FLUX_FLASH_ATTN_KERNEL_GPU: u64 = 0x0D40_0000; // private Codec PPGTT
const FLUX_FLASH_ATTN_ARENA_GPU: u64 = 0x1400_0000;
pub(crate) const FLUX_FLASH_ATTN_MAX_ARENA_BYTES: usize = 32 * 1024 * 1024;
pub(crate) const FLUX_FLASH_ATTN_HEAD_DIM: usize = 128;
pub(crate) const FLUX_FLASH_ATTN_MAX_HEADS: u32 = 24;
pub(crate) const FLUX_FLASH_ATTN_MAX_SEQ_LEN: u32 = 8192;
const FLUX_FLASH_ATTN_Q_TRIPLES_PER_GROUP: u32 = 16; // 48 queries per 16x16 workgroup
const FLUX_FLASH_ATTN_GROUP_THREADS: u32 = 16;       // 16 SIMD16 subgroups sharing 8 KiB SLM

const _: () = assert!(
    LZ4_DECODE_KERNEL_GPU + LZ4_DECODE_BIN.len().next_multiple_of(4096) as u64
        <= FLUX_FLASH_ATTN_KERNEL_GPU
);
const _: () = assert!(LZ4_ARENA_GPU + LZ4_ARENA_BYTES as u64 <= FLUX_FLASH_ATTN_ARENA_GPU);
const _: () = assert!(
    FLUX_FLASH_ATTN_ARENA_GPU + FLUX_FLASH_ATTN_MAX_ARENA_BYTES as u64
        <= DIRECT_RCS_PPGTT_LIMIT_BYTES
);

#[derive(Clone, Copy)]
struct FluxFlashAttnResources {
    state: DirectRcsState,
    upload: UploadedKernelArtifact,
}
unsafe impl Send for FluxFlashAttnResources {}
unsafe impl Sync for FluxFlashAttnResources {}

static FLUX_FLASH_ATTN_RESOURCES: Mutex<Option<FluxFlashAttnResources>> = Mutex::new(None);

fn select_flux_flash_attn_artifact(dev: super::Dev) -> Option<GpgpuKernelArtifact> {
    if FLUX_FLASH_ATTN_ADLS_ARTIFACT
        .target_policy
        .supports(dev.device_id, dev.revision_id)
    {
        Some(FLUX_FLASH_ATTN_ADLS_ARTIFACT)
    } else if FLUX_FLASH_ATTN_RPLS_ARTIFACT
        .target_policy
        .supports(dev.device_id, dev.revision_id)
    {
        Some(FLUX_FLASH_ATTN_RPLS_ARTIFACT)
    } else {
        None
    }
}

fn flux_flash_attn_resources(dev: super::Dev) -> Option<FluxFlashAttnResources> {
    if let Some(res) = *FLUX_FLASH_ATTN_RESOURCES.lock() {
        return Some(res);
    }
    let artifact = select_flux_flash_attn_artifact(dev)?;
    let state = codec_rcs_state_once()?;
    let upload = upload_ppgtt_resident_artifact(dev, artifact, FLUX_FLASH_ATTN_KERNEL_GPU)?;
    if !direct_rcs_forcewake(dev)
        || !direct_rcs_map_state(dev, state)
        || !direct_rcs_init_ppgtt(state)
        || !direct_rcs_map_ppgtt_kernel(state, upload.gpu, upload.phys, upload.mapped_bytes)
    {
        quarantine_direct_rcs_lane(DirectRcsLane::Codec, "flux-attn-initialization-failed");
        return None;
    }
    let res = FluxFlashAttnResources { state, upload };
    *FLUX_FLASH_ATTN_RESOURCES.lock() = Some(res);
    crate::log_info!(
        target: "gpgpu";
        "intel/gpgpu: flux-flash-attn ready=1 device=0x{:04X}:0x{:02X} ring_phys=0x{:X}\n",
        dev.device_id,
        dev.revision_id,
        state.ring_phys
    );
    Some(res)
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn dispatch_flux_flash_attn_pages(
    pages: &[u64],
    q_offset: usize,
    k_offset: usize,
    v_offset: usize,
    out_offset: usize,
    heads: u32,
    seq_len: u32,
    scale: f32,
) -> Result<(), i32> {
    if heads == 0
        || heads > FLUX_FLASH_ATTN_MAX_HEADS
        || seq_len == 0
        || seq_len > FLUX_FLASH_ATTN_MAX_SEQ_LEN
        || !scale.is_finite()
        || pages.is_empty()
    {
        return Err(-22);
    }
    let arena_bytes = pages.len().checked_mul(4096).ok_or(-22)?;
    if arena_bytes > FLUX_FLASH_ATTN_MAX_ARENA_BYTES {
        return Err(-22);
    }
    let elems = (heads as usize)
        .checked_mul(seq_len as usize)
        .and_then(|hs| hs.checked_mul(FLUX_FLASH_ATTN_HEAD_DIM))
        .ok_or(-22)?;
    let in_bytes = elems.checked_mul(2).ok_or(-22)?;
    let out_bytes = elems.checked_mul(4).ok_or(-22)?;
    if (q_offset | k_offset | v_offset | out_offset) & 63 != 0 {
        return Err(-22);
    }
    let q_end = q_offset.checked_add(in_bytes).ok_or(-22)?;
    let k_end = k_offset.checked_add(in_bytes).ok_or(-22)?;
    let v_end = v_offset.checked_add(in_bytes).ok_or(-22)?;
    let out_end = out_offset.checked_add(out_bytes).ok_or(-22)?;
    if q_end > arena_bytes || k_end > arena_bytes || v_end > arena_bytes || out_end > arena_bytes {
        return Err(-22);
    }
    let overlaps_out = |start: usize, end: usize| start < out_end && out_offset < end;
    if overlaps_out(q_offset, q_end)
        || overlaps_out(k_offset, k_end)
        || overlaps_out(v_offset, v_end)
    {
        return Err(-22);
    }

    let dev = super::claimed_device().ok_or(-19)?;
    if select_flux_flash_attn_artifact(dev).is_none() {
        return Err(-95);
    }
    if CODEC_RCS_CONTEXT_QUARANTINED.load(Ordering::Acquire)
        || CODEC_RCS_GGTT_MAPPING.get().copied() == Some(false)
    {
        return Err(-19);
    }

    // Serialize with LZ4 on DirectRcsLane::Codec using the shared lane flag.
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
    let mut admission = Lz4Admission { inflight: false };

    let resources = flux_flash_attn_resources(dev).ok_or(-5)?;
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

    if !encode_flux_flash_attn_batch(
        resources,
        q_offset,
        k_offset,
        v_offset,
        out_offset,
        in_bytes,
        out_bytes,
        heads,
        seq_len,
        FLUX_FLASH_ATTN_Q_TRIPLES_PER_GROUP,
        scale,
    ) {
        return Err(-22);
    }

    let _gt_boost = TransientGtBoostGuard {
        dev,
        lease: super::gt_state::acquire_transient_gt_boost(dev),
    };
    let admission_started = direct_rcs_now_tick();
    loop {
        match direct_rcs_submit_batch_on_lane_state(dev, resources.state, DirectRcsLane::Codec) {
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
        let observed = direct_rcs_read_result_slot(resources.state, FLUX_ATTN_POST_MARKER_SLOT);
        let proof = direct_rcs_retirement_proof_on_lane(
            resources.state,
            DirectRcsLane::Codec,
            observed == FLUX_ATTN_POST_MARKER,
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
                    "flux-attn-context-save-timeout"
                } else {
                    "flux-attn-marker-timeout"
                },
            );
            admission.inflight = false;
            return Err(-32);
        }
        core::hint::spin_loop();
    }
}
