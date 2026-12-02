include!(
    "../../../../crates/trueos-shader/gpgpu/kernels/artifacts/adls/cpp/hair_ribbons.contract.rs"
);

const HAIR_CONTROL_HEADER_BYTES: usize = core::mem::size_of::<[u32; 32]>();
const HAIR_CONTROL_POINT_BYTES: usize = core::mem::size_of::<[f32; 3]>();
const HAIR_CONTROL_SEGMENT_BYTES: usize = 16;
const HAIR_CONTROL_QUAD_BYTES: usize = core::mem::size_of::<[[f32; 5]; 4]>();
const HAIR_CONTROL_PAGE_BYTES: usize = 4096;
const HAIR_CONTROL_IDD: usize = 0x400;
const HAIR_CONTROL_BINDING: usize = 0x440;
const HAIR_CONTROL_SURFACES: [usize; 3] = [0x480, 0x4C0, 0x500];
const HAIR_CONTROL_PAYLOAD: usize = 0x540;
const HAIR_CONTROL_RESULT_SLOT: usize = 0;
const HAIR_CONTROL_RESULT_COOKIE: u32 = 0x4841_4952;

// SystemService private PPGTT. The VA is owned by one probe at a time.
const HAIR_CONTROL_KERNEL_GPU: u64 = 0x1120_0000;
const HAIR_CONTROL_INPUT_GPU: u64 = 0x1121_0000;
const HAIR_CONTROL_OUTPUT_GPU: u64 = 0x1180_0000;
const HAIR_CONTROL_GPU_LIMIT: u64 = crate::r::ui_surface::UI_SURFACE_GPU_BASE;
static HAIR_CONTROL_IN_USE: AtomicBool = AtomicBool::new(false);
static HAIR_CONTROL_UPLOAD: Mutex<Option<UploadedKernelArtifact>> = Mutex::new(None);

embedded_compute_artifact!(
    HAIR_RIBBONS_BIN,
    HAIR_RIBBONS_SPV,
    HAIR_RIBBONS_BIN_STORAGE,
    "../../../../crates/trueos-shader/gpgpu/kernels/artifacts/adls/cpp/hair_ribbons.bin"
);
const HAIR_CONTROL_ARTIFACT: GpgpuKernelArtifact = GpgpuKernelArtifact::contracted(
    "hair_ribbons",
    HAIR_RIBBONS_BIN,
    HAIR_RIBBONS_SPV,
    &HAIR_RIBBONS_ADLS_CPP_ABI_CONTRACT,
);

const _: () = {
    let contract = HAIR_RIBBONS_ADLS_CPP_ABI_CONTRACT;
    assert!(matches!(contract.validate(), Ok(())));
    assert!(contract.simd_width == 16 && contract.grf_count == 128);
    assert!(contract.slm_bytes == 0 && contract.scratch_bytes == 0);
    assert!(contract.cross_thread_data_bytes == 96 && contract.per_thread_data_bytes == 96);
    assert!(contract.bindings.len() == 3 && contract.payload_args.len() == 3);
    let implicit = contract.implicit_payload_args;
    assert!(implicit.len() == 4);
    assert!(matches!(
        implicit[0].kind,
        GpgpuArtifactImplicitArgKind::GlobalIdOffset
    ));
    assert!(implicit[0].offset_bytes == 0 && implicit[0].size_bytes == 12);
    assert!(matches!(
        implicit[1].kind,
        GpgpuArtifactImplicitArgKind::LocalSize
    ));
    assert!(implicit[1].offset_bytes == 12 && implicit[1].size_bytes == 12);
    assert!(matches!(
        implicit[2].kind,
        GpgpuArtifactImplicitArgKind::EnqueuedLocalSize
    ));
    assert!(implicit[2].offset_bytes == 32 && implicit[2].size_bytes == 12);
    assert!(matches!(
        implicit[3].kind,
        GpgpuArtifactImplicitArgKind::PrivateBaseStateless
    ));
    assert!(implicit[3].offset_bytes == 72 && implicit[3].size_bytes == 8);
    let per_thread = contract.per_thread_payload_args;
    assert!(per_thread.len() == 1);
    assert!(matches!(
        per_thread[0].kind,
        GpgpuArtifactPerThreadArgKind::LocalId
    ));
    assert!(per_thread[0].offset_bytes == 0 && per_thread[0].size_bytes == 96);
    let mut index = 0;
    while index < 3 {
        assert!(contract.bindings[index].arg_index as usize == index);
        assert!(contract.bindings[index].bti as usize == index);
        assert!(contract.payload_args[index].arg_index as usize == index);
        assert!(contract.payload_args[index].offset_bytes as usize == 48 + index * 8);
        assert!(contract.payload_args[index].size_bytes == 8);
        index += 1;
    }
    assert!(DIRECT_RCS_GPU_VA_PARTICLE_CRAFT_LIMIT <= HAIR_CONTROL_KERNEL_GPU);
    assert!(HAIR_CONTROL_KERNEL_GPU + HAIR_RIBBONS_BIN.len() as u64 <= HAIR_CONTROL_INPUT_GPU);
    assert!(HAIR_CONTROL_GPU_LIMIT <= DIRECT_RCS_PPGTT_LIMIT_BYTES);
};

/// A GPU ribbon producer for a resident Render0 Float5 vertex stream. Each
/// input slot owns its header and two poses, and only the selected slot is
/// read. The caller must retire a draw before rewriting its vertex stream.
pub(crate) struct HairControlGpu {
    input_phys: u64,
    input_virt: *mut u8,
    input_bytes: usize,
    slot_bytes: usize,
    slot_stride: usize,
    slot_initialized: [bool; 2],
    segments_bytes: usize,
    segment_count: u32,
    point_count: u32,
    pose_bytes: usize,
    output_phys: u64,
    output_map_bytes: usize,
    output_vertex_bytes: usize,
    upload: UploadedKernelArtifact,
    mapped_state: Option<DirectRcsState>,
    ppgtt_generation: Option<u64>,
    retirement_uncertain: bool,
}

// DMA backing is exclusively owned by this producer. Shared RCS state is
// accessed under DIRECT_RCS_SUBMIT_LOCK regardless of the owning CPU.
unsafe impl Send for HairControlGpu {}

pub(crate) fn prepare_hair_control(
    output_phys: u64,
    output_bytes: usize,
    segments: &[u8],
    points: usize,
) -> Result<HairControlGpu, &'static str> {
    let dev = super::claimed_device().ok_or("hair-control-no-device")?;
    let physical = crate::pci::config_read_u32(dev.bus, dev.slot, dev.function, 0);
    let revision = crate::pci::config_read_u32(dev.bus, dev.slot, dev.function, 8) as u8;
    if (physical, revision) != (0x4680_8086, 0x0C)
        || (dev.device_id, dev.revision_id) != (0x4680, 0x0C)
    {
        return Err("hair-control-requires-physical-adls");
    }
    let segment_count = segments.len() / HAIR_CONTROL_SEGMENT_BYTES;
    if points == 0
        || segment_count == 0
        || !segments.len().is_multiple_of(HAIR_CONTROL_SEGMENT_BYTES)
        || output_phys == 0
        || !output_phys.is_multiple_of(HAIR_CONTROL_PAGE_BYTES as u64)
    {
        return Err("hair-control-shape");
    }
    let pose_bytes = points
        .checked_mul(HAIR_CONTROL_POINT_BYTES)
        .ok_or("hair-control-shape")?;
    let slot_bytes = pose_bytes
        .checked_mul(2)
        .and_then(|bytes| bytes.checked_add(HAIR_CONTROL_HEADER_BYTES))
        .ok_or("hair-control-shape")?;
    let slot_stride = align_up(slot_bytes, HAIR_CONTROL_PAGE_BYTES).ok_or("hair-control-shape")?;
    let input_bytes = slot_stride
        .checked_mul(2)
        .and_then(|bytes| bytes.checked_add(segments.len()))
        .and_then(|bytes| align_up(bytes, HAIR_CONTROL_PAGE_BYTES))
        .ok_or("hair-control-shape")?;
    let output_vertex_bytes = segment_count
        .checked_mul(HAIR_CONTROL_QUAD_BYTES)
        .ok_or("hair-control-shape")?;
    let output_map_bytes =
        align_up(output_vertex_bytes, HAIR_CONTROL_PAGE_BYTES).ok_or("hair-control-shape")?;
    if input_bytes as u64 > HAIR_CONTROL_OUTPUT_GPU - HAIR_CONTROL_INPUT_GPU
        || output_map_bytes > output_bytes
        || output_map_bytes as u64 > HAIR_CONTROL_GPU_LIMIT - HAIR_CONTROL_OUTPUT_GPU
        || output_phys.checked_add(output_map_bytes as u64).is_none()
    {
        return Err("hair-control-shape");
    }

    let upload = {
        let mut resident = HAIR_CONTROL_UPLOAD.lock();
        match *resident {
            Some(upload) => upload,
            None => {
                let upload = upload_artifact_bytes(
                    dev,
                    HAIR_CONTROL_ARTIFACT,
                    HAIR_CONTROL_KERNEL_GPU,
                    HAIR_RIBBONS_BIN,
                    HAIR_RIBBONS_SPV,
                    "embedded",
                    "shell3-hair-control-probe",
                    HAIR_RIBBONS_SPV.len(),
                    GpgpuArtifactAddressSpace::CallerPpgtt,
                    None,
                )
                .ok_or("hair-control-upload")?;
                *resident = Some(upload);
                upload
            }
        }
    };
    if HAIR_CONTROL_IN_USE.swap(true, Ordering::AcqRel) {
        return Err("hair-control-in-use");
    }
    let Some((input_phys, input_virt)) =
        crate::dma::alloc_ppgtt(input_bytes, HAIR_CONTROL_PAGE_BYTES)
    else {
        HAIR_CONTROL_IN_USE.store(false, Ordering::Release);
        return Err("hair-control-input-alloc");
    };
    // The slot payload is published on first use. Segments are immutable.
    let segment_virt = unsafe { input_virt.add(2 * slot_stride) };
    unsafe { core::ptr::copy_nonoverlapping(segments.as_ptr(), segment_virt, segments.len()) };
    super::dma_flush(segment_virt, segments.len());

    Ok(HairControlGpu {
        input_phys,
        input_virt,
        input_bytes,
        slot_bytes,
        slot_stride,
        slot_initialized: [false; 2],
        segments_bytes: segments.len(),
        segment_count: segment_count as u32,
        point_count: points as u32,
        pose_bytes,
        output_phys,
        output_map_bytes,
        output_vertex_bytes,
        upload,
        mapped_state: None,
        ppgtt_generation: None,
        retirement_uncertain: false,
    })
}

impl HairControlGpu {
    pub(crate) fn expand(
        &mut self,
        slot: usize,
        header: [u32; 32],
        poses: Option<(&[u8], &[u8])>,
    ) -> Result<(), &'static str> {
        if self.retirement_uncertain {
            return Err("hair-control-retirement-uncertain");
        }
        if slot >= self.slot_initialized.len()
            || header[0] != self.segment_count
            || header[1] != self.point_count
            || poses.is_some_and(|(previous, latest)| {
                previous.len() != self.pose_bytes || latest.len() != self.pose_bytes
            })
            || (poses.is_none() && !self.slot_initialized[slot])
        {
            return Err("hair-control-slot-shape");
        }
        let _guard = DIRECT_RCS_SUBMIT_LOCK
            .try_lock()
            .ok_or("hair-control-rcs-busy")?;
        let dev = super::claimed_device().ok_or("hair-control-no-device")?;
        let state = direct_rcs_state_once(dev).ok_or("hair-control-rcs-unavailable")?;
        let runtime = DIRECT_RCS_SUBMIT_RUNTIME.lock();
        if runtime.pending.is_some()
            || (runtime.context_initialized
                && (direct_rcs_read_lrc_ring_head(state) & (DIRECT_RCS_RING_BYTES as u32 - 1))
                    != runtime.ring_tail_bytes as u32)
        {
            return Err("hair-control-rcs-busy");
        }
        drop(runtime);
        if !direct_rcs_forcewake(dev) || !direct_rcs_map_state(dev, state) {
            return Err("hair-control-rcs-preflight");
        }
        let generation = DIRECT_RCS_PPGTT_GENERATION.load(Ordering::Relaxed);
        if self.ppgtt_generation != Some(generation) {
            if !direct_rcs_init_ppgtt(state) {
                return Err("hair-control-ppgtt-init");
            }
            self.mapped_state = Some(state);
            if !direct_rcs_map_ppgtt_kernel(
                state,
                self.upload.gpu,
                self.upload.phys,
                self.upload.mapped_bytes,
            ) || !direct_rcs_map_ppgtt_kernel(
                state,
                HAIR_CONTROL_INPUT_GPU,
                self.input_phys,
                self.input_bytes,
            ) || !direct_rcs_map_ppgtt_kernel(
                state,
                HAIR_CONTROL_OUTPUT_GPU,
                self.output_phys,
                self.output_map_bytes,
            ) {
                return Err("hair-control-ppgtt-map");
            }
            self.ppgtt_generation = Some(DIRECT_RCS_PPGTT_GENERATION.load(Ordering::Relaxed));
        }

        let offset = slot * self.slot_stride;
        let slot_virt = unsafe { self.input_virt.add(offset) };
        unsafe {
            core::ptr::copy_nonoverlapping(
                header.as_ptr().cast::<u8>(),
                slot_virt,
                HAIR_CONTROL_HEADER_BYTES,
            );
            if let Some((previous, latest)) = poses {
                let previous_dst = slot_virt.add(HAIR_CONTROL_HEADER_BYTES);
                core::ptr::copy_nonoverlapping(previous.as_ptr(), previous_dst, self.pose_bytes);
                core::ptr::copy_nonoverlapping(
                    latest.as_ptr(),
                    previous_dst.add(self.pose_bytes),
                    self.pose_bytes,
                );
                self.slot_initialized[slot] = true;
            }
        }
        let publication_bytes = if poses.is_some() {
            self.slot_bytes
        } else {
            HAIR_CONTROL_HEADER_BYTES
        };
        super::dma_flush(slot_virt, publication_bytes);

        if !encode_hair_control_batch(state, self, HAIR_CONTROL_INPUT_GPU + offset as u64) {
            return Err("hair-control-batch");
        }
        match direct_rcs_submit_batch_state(dev, state) {
            DirectRcsSubmissionState::Rejected => return Err("hair-control-rcs-busy"),
            DirectRcsSubmissionState::Ambiguous => {
                self.retirement_uncertain = true;
                return Err("hair-control-retirement-uncertain");
            }
            DirectRcsSubmissionState::Submitted => {}
        }
        let observed = direct_rcs_poll_result_slot_timeout_ms(
            state,
            HAIR_CONTROL_RESULT_SLOT,
            HAIR_CONTROL_RESULT_COOKIE,
            UI4_COMPUTE_PRODUCER_RETIRE_TIMEOUT_MS,
        );
        if observed != HAIR_CONTROL_RESULT_COOKIE {
            self.retirement_uncertain = true;
            return Err("hair-control-retirement-uncertain");
        }
        Ok(())
    }

    /// False leaves the shared vertex backing and DMA input resident. The
    /// caller may recycle the output only when this and Render0 retirement succeed.
    pub(crate) fn release(self) -> bool {
        if self.retirement_uncertain {
            return false;
        }
        if let Some(state) = self.mapped_state {
            let _guard = DIRECT_RCS_SUBMIT_LOCK.lock();
            if direct_rcs_context_is_quarantined()
                || DIRECT_RCS_SUBMIT_RUNTIME.lock().pending.is_some()
            {
                return false;
            }
            for (gpu, phys, bytes) in [
                (
                    HAIR_CONTROL_OUTPUT_GPU,
                    self.output_phys,
                    self.output_map_bytes,
                ),
                (HAIR_CONTROL_INPUT_GPU, self.input_phys, self.input_bytes),
            ] {
                if !direct_rcs_unmap_ppgtt_region_exact(state, gpu, phys, bytes)
                    || !direct_rcs_flush_ppgtt_pte_range(state, gpu, bytes)
                {
                    return false;
                }
            }
        }
        crate::dma::dealloc(self.input_virt, self.input_bytes);
        HAIR_CONTROL_IN_USE.store(false, Ordering::Release);
        true
    }
}

fn encode_hair_control_batch(state: DirectRcsState, hair: &HairControlGpu, slot_gpu: u64) -> bool {
    let contract = HAIR_RIBBONS_ADLS_CPP_ABI_CONTRACT;
    let cross_thread = contract.cross_thread_data_bytes as usize;
    let indirect_bytes = cross_thread + contract.per_thread_data_bytes as usize;
    let pointers = [
        slot_gpu,
        HAIR_CONTROL_INPUT_GPU + (2 * hair.slot_stride) as u64,
        HAIR_CONTROL_OUTPUT_GPU,
    ];
    let surface_bytes = [
        hair.slot_bytes,
        hair.segments_bytes,
        hair.output_vertex_bytes,
    ];

    if !direct_rcs_write_interface_descriptor_at(
        state,
        HAIR_CONTROL_IDD,
        HAIR_CONTROL_BINDING,
        contract.entry_offset,
        HAIR_CONTROL_SURFACES.len() as u32,
        (cross_thread / 32) as u32,
    ) || !direct_rcs_write_particle_binding_table(
        state,
        HAIR_CONTROL_BINDING,
        &HAIR_CONTROL_SURFACES,
    ) || !direct_rcs_write_particle_payload(
        state,
        HAIR_CONTROL_PAYLOAD,
        cross_thread,
        indirect_bytes,
        &pointers,
    ) {
        return false;
    }
    for (offset, (gpu, bytes)) in HAIR_CONTROL_SURFACES
        .into_iter()
        .zip(pointers.into_iter().zip(surface_bytes))
    {
        if !direct_rcs_write_buffer_surface_state(state, offset, gpu, bytes) {
            return false;
        }
    }

    let batch = unsafe {
        core::slice::from_raw_parts_mut(state.batch_virt.cast::<u32>(), HAIR_CONTROL_IDD / 4)
    };
    let mut cursor = 0;
    let ok = direct_rcs_push_gpgpu_prologue_with_instruction_base(
        batch,
        &mut cursor,
        state.gpu_va.batch,
        hair.upload.gpu,
        ((indirect_bytes / 32) as u32) << 16,
    ) && direct_rcs_push(batch, &mut cursor, MEDIA_STATE_FLUSH_CMD)
        && direct_rcs_push(batch, &mut cursor, 0)
        && direct_rcs_push(batch, &mut cursor, MEDIA_INTERFACE_DESCRIPTOR_LOAD_CMD)
        && direct_rcs_push(batch, &mut cursor, 0)
        && direct_rcs_push(batch, &mut cursor, COPY_RECT_IDD_BYTES as u32)
        && direct_rcs_push(batch, &mut cursor, HAIR_CONTROL_IDD as u32)
        && direct_rcs_push_gpgpu_walker_2d(
            batch,
            &mut cursor,
            HAIR_CONTROL_PAYLOAD,
            indirect_bytes,
            hair.segment_count.div_ceil(16),
            1,
            GPGPU_WALKER_SIMD16_MASK,
        )
        && direct_rcs_push(batch, &mut cursor, MEDIA_STATE_FLUSH_CMD)
        && direct_rcs_push(batch, &mut cursor, 0)
        && direct_rcs_push_gpgpu_dispatch_epilogue(
            batch,
            &mut cursor,
            state.gpu_va.result,
            HAIR_CONTROL_RESULT_SLOT,
            HAIR_CONTROL_RESULT_COOKIE,
        );
    if ok {
        let cookie = unsafe { state.result_virt.add(HAIR_CONTROL_RESULT_SLOT * 4) };
        unsafe { cookie.cast::<u64>().write_volatile(0) };
        super::dma_flush(cookie, core::mem::size_of::<u64>());
        super::dma_flush(state.batch_virt, HAIR_CONTROL_PAYLOAD + indirect_bytes);
    }
    ok
}
