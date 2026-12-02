include!(
    "../../../../crates/trueos-shader/gpgpu/kernels/artifacts/adls/cpp/emomodel_skin.contract.rs"
);

const EMOMODEL_SKIN_BIND_BYTES: usize = 56;
const EMOMODEL_SKIN_JOINT_BYTES: usize = 48;
const EMOMODEL_SKIN_FRAME_BYTES: usize = core::mem::size_of::<[f32; 24]>();
const EMOMODEL_SKIN_VERTEX_BYTES: usize = 20;
const EMOMODEL_SKIN_PAGE_BYTES: usize = 4096;
const EMOMODEL_SKIN_IDD: usize = 0x400;
const EMOMODEL_SKIN_BINDING: usize = 0x440;
const EMOMODEL_SKIN_SURFACES: [usize; 4] = [0x480, 0x4C0, 0x500, 0x540];
const EMOMODEL_SKIN_PAYLOAD: usize = 0x580;
const EMOMODEL_SKIN_RESULT_SLOT: usize = 0;
const EMOMODEL_SKIN_RESULT_COOKIE: u32 = 0x534B_494E;

// A private SystemService PPGTT range above the UI-surface spill bank.
const EMOMODEL_SKIN_KERNEL_GPU: u64 = 0x6000_0000;
const EMOMODEL_SKIN_INPUT_GPU: u64 = 0x6001_0000;
const EMOMODEL_SKIN_OUTPUT_GPU: u64 = 0x6080_0000;
const EMOMODEL_SKIN_GPU_LIMIT: u64 = 0x6100_0000;
pub(crate) const EMOMODEL_SKIN_OUTPUT_MAX_VERTICES: usize =
    (EMOMODEL_SKIN_GPU_LIMIT - EMOMODEL_SKIN_OUTPUT_GPU) as usize / EMOMODEL_SKIN_VERTEX_BYTES;
static EMOMODEL_SKIN_IN_USE: AtomicBool = AtomicBool::new(false);
static EMOMODEL_SKIN_UPLOAD: Mutex<Option<UploadedKernelArtifact>> = Mutex::new(None);

embedded_compute_artifact!(
    EMOMODEL_SKIN_BIN,
    EMOMODEL_SKIN_SPV,
    EMOMODEL_SKIN_BIN_STORAGE,
    "../../../../crates/trueos-shader/gpgpu/kernels/artifacts/adls/cpp/emomodel_skin.bin"
);
const EMOMODEL_SKIN_ARTIFACT: GpgpuKernelArtifact = GpgpuKernelArtifact::contracted(
    "emomodel_skin",
    EMOMODEL_SKIN_BIN,
    EMOMODEL_SKIN_SPV,
    &EMOMODEL_SKIN_ADLS_CPP_ABI_CONTRACT,
);

const _: () = {
    let abi = EMOMODEL_SKIN_ADLS_CPP_ABI_CONTRACT;
    assert!(matches!(abi.validate(), Ok(())));
    assert!(abi.simd_width == 16 && abi.grf_count == 128);
    assert!(abi.slm_bytes == 0 && abi.scratch_bytes == 0);
    assert!(abi.cross_thread_data_bytes == 96 && abi.per_thread_data_bytes == 96);
    assert!(abi.bindings.len() == 4 && abi.payload_args.len() == 6);
    let mut index = 0;
    while index < abi.bindings.len() {
        let binding = abi.bindings[index];
        let pointer = abi.payload_args[index];
        assert!(binding.arg_index as usize == index && binding.bti as usize == index);
        assert!(matches!(pointer.kind, GpgpuArtifactArgKind::ByPointer));
        assert!(pointer.arg_index as usize == index);
        assert!(pointer.offset_bytes as usize == 48 + index * 8 && pointer.size_bytes == 8);
        index += 1;
    }
    while index < abi.payload_args.len() {
        let count = abi.payload_args[index];
        assert!(matches!(count.kind, GpgpuArtifactArgKind::ByValue));
        assert!(count.arg_index as usize == index);
        assert!(count.offset_bytes as usize == 80 + (index - 4) * 4 && count.size_bytes == 4);
        index += 1;
    }
    assert!(crate::r::ui_surface::UI_SURFACE_GPU_SPILL_LIMIT <= EMOMODEL_SKIN_KERNEL_GPU);
    assert!(EMOMODEL_SKIN_KERNEL_GPU + EMOMODEL_SKIN_BIN.len() as u64 <= EMOMODEL_SKIN_INPUT_GPU);
    assert!(EMOMODEL_SKIN_GPU_LIMIT <= DIRECT_RCS_MSAA_SOURCE_GPU);
    assert!(EMOMODEL_SKIN_GPU_LIMIT <= DIRECT_RCS_PPGTT_LIMIT_BYTES);
    assert!(EMOMODEL_SKIN_PAYLOAD + 192 <= DIRECT_RCS_BATCH_BYTES);
    assert!(EMOMODEL_SKIN_OUTPUT_MAX_VERTICES <= 1 << f32::MANTISSA_DIGITS);
};

/// The renderer owns the output allocation and retires its previous draw
/// before invoking this producer again. A successful dispatch publishes the
/// same physical pages through the render PPGTT without a CPU vertex copy.
pub(crate) struct EmomodelSkinGpu {
    input_phys: u64,
    input_virt: *mut u8,
    input_bytes: usize,
    bind_bytes: usize,
    palette_offset: usize,
    palette_bytes: usize,
    frame_offset: usize,
    output_phys: u64,
    output_map_bytes: usize,
    output_vertex_bytes: usize,
    scatter_capacity: Option<u32>,
    vertex_count: u32,
    joint_count: u32,
    upload: UploadedKernelArtifact,
    mapped_state: Option<DirectRcsState>,
    ppgtt_generation: Option<u64>,
    retirement_uncertain: bool,
}

// The producer exclusively owns its input DMA allocation. DirectRCS state
// and page-table mutations are serialized by DIRECT_RCS_SUBMIT_LOCK.
unsafe impl Send for EmomodelSkinGpu {}

pub(crate) fn prepare_emomodel_skin(
    output_phys: u64,
    output_bytes: usize,
    bind: &[u8],
    joint_count: usize,
) -> Result<EmomodelSkinGpu, &'static str> {
    prepare_emomodel_skin_output(output_phys, output_bytes, bind, joint_count, None)
}

/// Bind this producer to a fixed-capacity draw allocation. The owner must
/// release the producer before recycling that allocation.
pub(crate) fn prepare_emomodel_skin_positions(
    output_phys: u64,
    output_bytes: usize,
    output_vertices: usize,
    bind: &[u8],
    joint_count: usize,
) -> Result<EmomodelSkinGpu, &'static str> {
    if !(1..=EMOMODEL_SKIN_OUTPUT_MAX_VERTICES).contains(&output_vertices) {
        return Err("emomodel-skin-shape");
    }
    let rows = bind.as_chunks::<EMOMODEL_SKIN_BIND_BYTES>().0;
    let mut previous = None;
    for row in rows {
        let destination = u32::from_le_bytes(row[12..16].try_into().unwrap());
        if destination as usize >= output_vertices
            || previous.is_some_and(|last| destination <= last)
            || row[16..24] != [0; 8]
        {
            return Err("emomodel-skin-scatter-indices");
        }
        previous = Some(destination);
    }
    prepare_emomodel_skin_output(
        output_phys,
        output_bytes,
        bind,
        joint_count,
        Some(output_vertices as u32),
    )
}

fn prepare_emomodel_skin_output(
    output_phys: u64,
    output_bytes: usize,
    bind: &[u8],
    joint_count: usize,
    scatter_capacity: Option<u32>,
) -> Result<EmomodelSkinGpu, &'static str> {
    let dev = super::claimed_device().ok_or("emomodel-skin-no-device")?;
    let physical = crate::pci::config_read_u32(dev.bus, dev.slot, dev.function, 0);
    let revision = crate::pci::config_read_u32(dev.bus, dev.slot, dev.function, 8) as u8;
    if (physical, revision) != (0x4680_8086, 0x0C)
        || (dev.device_id, dev.revision_id) != (0x4680, 0x0C)
    {
        return Err("emomodel-skin-requires-physical-adls");
    }
    let vertex_count = bind.len() / EMOMODEL_SKIN_BIND_BYTES;
    if vertex_count == 0
        || joint_count == 0
        || !bind.len().is_multiple_of(EMOMODEL_SKIN_BIND_BYTES)
        || output_phys == 0
        || !output_phys.is_multiple_of(EMOMODEL_SKIN_PAGE_BYTES as u64)
    {
        return Err("emomodel-skin-shape");
    }
    let palette_offset = align_up(bind.len(), 64).ok_or("emomodel-skin-shape")?;
    let palette_bytes = joint_count
        .checked_mul(EMOMODEL_SKIN_JOINT_BYTES)
        .ok_or("emomodel-skin-shape")?;
    let frame_offset = palette_offset
        .checked_add(palette_bytes)
        .and_then(|bytes| align_up(bytes, 64))
        .ok_or("emomodel-skin-shape")?;
    let input_bytes = frame_offset
        .checked_add(EMOMODEL_SKIN_FRAME_BYTES)
        .and_then(|bytes| align_up(bytes, EMOMODEL_SKIN_PAGE_BYTES))
        .ok_or("emomodel-skin-shape")?;
    let output_vertex_count = scatter_capacity.map_or(vertex_count, |count| count as usize);
    let output_vertex_bytes = output_vertex_count
        .checked_mul(EMOMODEL_SKIN_VERTEX_BYTES)
        .ok_or("emomodel-skin-shape")?;
    let output_map_bytes =
        align_up(output_vertex_bytes, EMOMODEL_SKIN_PAGE_BYTES).ok_or("emomodel-skin-shape")?;
    if input_bytes as u64 > EMOMODEL_SKIN_OUTPUT_GPU - EMOMODEL_SKIN_INPUT_GPU
        || output_map_bytes > output_bytes
        || output_map_bytes as u64 > EMOMODEL_SKIN_GPU_LIMIT - EMOMODEL_SKIN_OUTPUT_GPU
        || output_phys.checked_add(output_map_bytes as u64).is_none()
    {
        return Err("emomodel-skin-shape");
    }

    let upload = {
        let mut resident = EMOMODEL_SKIN_UPLOAD.lock();
        match *resident {
            Some(upload) => upload,
            None => {
                let upload = upload_artifact_bytes(
                    dev,
                    EMOMODEL_SKIN_ARTIFACT,
                    EMOMODEL_SKIN_KERNEL_GPU,
                    EMOMODEL_SKIN_BIN,
                    EMOMODEL_SKIN_SPV,
                    "embedded",
                    "emomodel-native-skinning",
                    EMOMODEL_SKIN_SPV.len(),
                    GpgpuArtifactAddressSpace::CallerPpgtt,
                    None,
                )
                .ok_or("emomodel-skin-upload")?;
                *resident = Some(upload);
                upload
            }
        }
    };
    if EMOMODEL_SKIN_IN_USE.swap(true, Ordering::AcqRel) {
        return Err("emomodel-skin-in-use");
    }
    let Some((input_phys, input_virt)) =
        crate::dma::alloc_ppgtt(input_bytes, EMOMODEL_SKIN_PAGE_BYTES)
    else {
        EMOMODEL_SKIN_IN_USE.store(false, Ordering::Release);
        return Err("emomodel-skin-input-alloc");
    };
    unsafe { core::ptr::copy_nonoverlapping(bind.as_ptr(), input_virt, bind.len()) };
    super::dma_flush(input_virt, bind.len());

    Ok(EmomodelSkinGpu {
        input_phys,
        input_virt,
        input_bytes,
        bind_bytes: bind.len(),
        palette_offset,
        palette_bytes,
        frame_offset,
        output_phys,
        output_map_bytes,
        output_vertex_bytes,
        scatter_capacity,
        vertex_count: vertex_count as u32,
        joint_count: joint_count as u32,
        upload,
        mapped_state: None,
        ppgtt_generation: None,
        retirement_uncertain: false,
    })
}

impl EmomodelSkinGpu {
    pub(crate) fn skin(&mut self, palette: &[u8], frame: &[f32; 24]) -> Result<(), &'static str> {
        if self.scatter_capacity.is_some() {
            return Err("emomodel-skin-frame-shape");
        }
        let mut frame = *frame;
        frame[19] = 0.0;
        self.dispatch(palette, &frame)
    }

    /// Recompute only XYZ at the selected vertex slots. The caller stages UVs
    /// and CPU-generated vertices and flushes them before this dispatch.
    pub(crate) fn skin_positions(
        &mut self,
        palette: &[u8],
        view_projection: &[f32; 16],
    ) -> Result<(), &'static str> {
        let capacity = self.scatter_capacity.ok_or("emomodel-skin-frame-shape")?;
        let mut frame = [0.0; 24];
        frame[..16].copy_from_slice(view_projection);
        frame[19] = capacity as f32;
        self.dispatch(palette, &frame)
    }

    fn dispatch(&mut self, palette: &[u8], frame: &[f32; 24]) -> Result<(), &'static str> {
        if self.retirement_uncertain {
            return Err("emomodel-skin-retirement-uncertain");
        }
        if palette.len() != self.palette_bytes || !frame.iter().all(|value| value.is_finite()) {
            return Err("emomodel-skin-frame-shape");
        }
        let _guard = DIRECT_RCS_SUBMIT_LOCK
            .try_lock()
            .ok_or("emomodel-skin-rcs-busy")?;
        if direct_rcs_context_is_quarantined() {
            return Err("emomodel-skin-rcs-unavailable");
        }
        let dev = super::claimed_device().ok_or("emomodel-skin-no-device")?;
        let state = direct_rcs_state_once(dev).ok_or("emomodel-skin-rcs-unavailable")?;
        let runtime = DIRECT_RCS_SUBMIT_RUNTIME.lock();
        if runtime.pending.is_some()
            || (runtime.context_initialized
                && (direct_rcs_read_lrc_ring_head(state) & (DIRECT_RCS_RING_BYTES as u32 - 1))
                    != runtime.ring_tail_bytes as u32)
        {
            return Err("emomodel-skin-rcs-busy");
        }
        drop(runtime);
        if !direct_rcs_forcewake(dev) || !direct_rcs_map_state(dev, state) {
            return Err("emomodel-skin-rcs-preflight");
        }
        let generation = DIRECT_RCS_PPGTT_GENERATION.load(Ordering::Relaxed);
        if self.ppgtt_generation != Some(generation) {
            if !direct_rcs_init_ppgtt(state) {
                return Err("emomodel-skin-ppgtt-init");
            }
            self.mapped_state = Some(state);
            if !direct_rcs_map_ppgtt_kernel(
                state,
                self.upload.gpu,
                self.upload.phys,
                self.upload.mapped_bytes,
            ) || !direct_rcs_map_ppgtt_kernel(
                state,
                EMOMODEL_SKIN_INPUT_GPU,
                self.input_phys,
                self.input_bytes,
            ) || !direct_rcs_map_ppgtt_kernel(
                state,
                EMOMODEL_SKIN_OUTPUT_GPU,
                self.output_phys,
                self.output_map_bytes,
            ) {
                // No dispatch used these ranges. Remove any data aliases
                // installed before the failure while this lane is idle.
                if self.unmap_data(state) {
                    self.mapped_state = None;
                }
                return Err("emomodel-skin-ppgtt-map");
            }
            self.ppgtt_generation = Some(DIRECT_RCS_PPGTT_GENERATION.load(Ordering::Relaxed));
        }
        let palette_dst = unsafe { self.input_virt.add(self.palette_offset) };
        unsafe {
            core::ptr::copy_nonoverlapping(palette.as_ptr(), palette_dst, palette.len());
            core::ptr::copy_nonoverlapping(
                frame.as_ptr().cast::<u8>(),
                self.input_virt.add(self.frame_offset),
                EMOMODEL_SKIN_FRAME_BYTES,
            );
        }
        super::dma_flush(
            palette_dst,
            self.frame_offset - self.palette_offset + EMOMODEL_SKIN_FRAME_BYTES,
        );
        if !encode_emomodel_skin_batch(state, self) {
            return Err("emomodel-skin-batch");
        }
        match direct_rcs_submit_batch_state(dev, state) {
            DirectRcsSubmissionState::Rejected => return Err("emomodel-skin-rcs-busy"),
            DirectRcsSubmissionState::Ambiguous => {
                self.retirement_uncertain = true;
                return Err("emomodel-skin-retirement-uncertain");
            }
            DirectRcsSubmissionState::Submitted => {}
        }
        if direct_rcs_poll_result_slot_timeout_ms(
            state,
            EMOMODEL_SKIN_RESULT_SLOT,
            EMOMODEL_SKIN_RESULT_COOKIE,
            UI4_COMPUTE_PRODUCER_RETIRE_TIMEOUT_MS,
        ) != EMOMODEL_SKIN_RESULT_COOKIE
        {
            self.retirement_uncertain = true;
            return Err("emomodel-skin-retirement-uncertain");
        }
        Ok(())
    }

    /// Keep both physical allocations pinned if retirement or unmapping is uncertain.
    pub(crate) fn release(self) -> bool {
        if self.retirement_uncertain {
            return false;
        }
        if let Some(state) = self.mapped_state {
            let _guard = DIRECT_RCS_SUBMIT_LOCK.lock();
            // SystemService submissions hold this lock through their poll.
            // A pending tail left after unlocking has no retirement proof.
            if direct_rcs_context_is_quarantined()
                || DIRECT_RCS_SUBMIT_RUNTIME.lock().pending.is_some()
                || !self.unmap_data(state)
            {
                return false;
            }
        }
        crate::dma::dealloc(self.input_virt, self.input_bytes);
        EMOMODEL_SKIN_IN_USE.store(false, Ordering::Release);
        true
    }

    fn unmap_data(&self, state: DirectRcsState) -> bool {
        let aliases = [
            (
                EMOMODEL_SKIN_OUTPUT_GPU,
                self.output_phys,
                self.output_map_bytes,
            ),
            (EMOMODEL_SKIN_INPUT_GPU, self.input_phys, self.input_bytes),
        ];
        let mut unmapped = true;
        for (gpu, phys, bytes) in aliases {
            unmapped &= direct_rcs_unmap_ppgtt_region_exact(state, gpu, phys, bytes)
                && direct_rcs_flush_ppgtt_pte_range(state, gpu, bytes);
        }
        unmapped
    }
}

fn encode_emomodel_skin_batch(state: DirectRcsState, skin: &EmomodelSkinGpu) -> bool {
    let contract = EMOMODEL_SKIN_ADLS_CPP_ABI_CONTRACT;
    let cross_thread = contract.cross_thread_data_bytes as usize;
    let indirect_bytes = cross_thread + contract.per_thread_data_bytes as usize;
    let pointers = [
        EMOMODEL_SKIN_INPUT_GPU,
        EMOMODEL_SKIN_INPUT_GPU + skin.palette_offset as u64,
        EMOMODEL_SKIN_INPUT_GPU + skin.frame_offset as u64,
        EMOMODEL_SKIN_OUTPUT_GPU,
    ];
    let surface_bytes = [
        skin.bind_bytes,
        skin.palette_bytes,
        EMOMODEL_SKIN_FRAME_BYTES,
        skin.output_vertex_bytes,
    ];

    if !direct_rcs_write_interface_descriptor_at(
        state,
        EMOMODEL_SKIN_IDD,
        EMOMODEL_SKIN_BINDING,
        contract.entry_offset,
        EMOMODEL_SKIN_SURFACES.len() as u32,
        (cross_thread / 32) as u32,
    ) || !direct_rcs_write_particle_binding_table(
        state,
        EMOMODEL_SKIN_BINDING,
        &EMOMODEL_SKIN_SURFACES,
    ) || !direct_rcs_write_particle_payload(
        state,
        EMOMODEL_SKIN_PAYLOAD,
        cross_thread,
        indirect_bytes,
        &pointers,
    ) {
        return false;
    }
    for (offset, (gpu, bytes)) in EMOMODEL_SKIN_SURFACES
        .into_iter()
        .zip(pointers.into_iter().zip(surface_bytes))
    {
        if !direct_rcs_write_buffer_surface_state(state, offset, gpu, bytes) {
            return false;
        }
    }

    unsafe {
        let counts = state
            .batch_virt
            .add(EMOMODEL_SKIN_PAYLOAD + 80)
            .cast::<u32>();
        counts.write_volatile(skin.vertex_count);
        counts.add(1).write_volatile(skin.joint_count);
    }

    let batch = unsafe {
        core::slice::from_raw_parts_mut(state.batch_virt.cast::<u32>(), EMOMODEL_SKIN_IDD / 4)
    };
    let mut cursor = 0;
    let ok = direct_rcs_push_gpgpu_prologue_with_instruction_base(
        batch,
        &mut cursor,
        state.gpu_va.batch,
        skin.upload.gpu,
        ((indirect_bytes / 32) as u32) << 16,
    ) && direct_rcs_push(batch, &mut cursor, MEDIA_STATE_FLUSH_CMD)
        && direct_rcs_push(batch, &mut cursor, 0)
        && direct_rcs_push(batch, &mut cursor, MEDIA_INTERFACE_DESCRIPTOR_LOAD_CMD)
        && direct_rcs_push(batch, &mut cursor, 0)
        && direct_rcs_push(batch, &mut cursor, COPY_RECT_IDD_BYTES as u32)
        && direct_rcs_push(batch, &mut cursor, EMOMODEL_SKIN_IDD as u32)
        && direct_rcs_push_gpgpu_walker_2d(
            batch,
            &mut cursor,
            EMOMODEL_SKIN_PAYLOAD,
            indirect_bytes,
            skin.vertex_count.div_ceil(16),
            1,
            GPGPU_WALKER_SIMD16_MASK,
        )
        && direct_rcs_push(batch, &mut cursor, MEDIA_STATE_FLUSH_CMD)
        && direct_rcs_push(batch, &mut cursor, 0)
        && direct_rcs_push_gpgpu_dispatch_epilogue(
            batch,
            &mut cursor,
            state.gpu_va.result,
            EMOMODEL_SKIN_RESULT_SLOT,
            EMOMODEL_SKIN_RESULT_COOKIE,
        );
    if ok {
        let cookie = unsafe { state.result_virt.add(EMOMODEL_SKIN_RESULT_SLOT * 4) };
        unsafe { cookie.cast::<u64>().write_volatile(0) };
        super::dma_flush(cookie, core::mem::size_of::<u64>());
        super::dma_flush(state.batch_virt, EMOMODEL_SKIN_PAYLOAD + indirect_bytes);
    }
    ok
}
