const FLUX_Q8_POST_MARKER: u32 = 0x464C_5138;
const FLUX_Q8_POST_MARKER_SLOT: usize = 4;
const FLUX_CONV_POST_MARKER: u32 = 0x464C_4333;
const FLUX_CONV_POST_MARKER_SLOT: usize = 6;
const FLUX_BATCH_POST_MARKER_SLOT: usize = 8;
// Keep every descriptor's binding table offset (`base + 64`) strictly below 64 KiB:
// Gen12 INTERFACE_DESCRIPTOR_DATA DW4 Binding Table Pointer is only bits [15:5],
// so putting state at >= 64 KiB truncates into the command stream and triggers MemoryCat.
const FLUX_BATCH_STATE_BASE: usize = 8 * 1024;
const FLUX_BATCH_STATE_HEADER_BYTES: usize = 384; // idd(64) + bti(64) + surfaces(256)
const FLUX_BATCH_MAX_DESCS: usize = 32;

const _: () = {
    assert!(FLUX_Q8_POST_MARKER_SLOT & 1 == 0);
    assert!(FLUX_CONV_POST_MARKER_SLOT & 1 == 0);
    assert!(FLUX_BATCH_POST_MARKER_SLOT & 1 == 0);
    assert!(FLUX_BATCH_STATE_BASE % 64 == 0);
    assert!(FLUX_BATCH_STATE_BASE + FLUX_BATCH_MAX_DESCS * 640 <= 0x10000);
    assert!(FLUX_BATCH_STATE_BASE + 2048 <= 0x10000);
    assert!(FLUX_BATCH_POST_MARKER_SLOT * 4 + 8 <= DIRECT_RCS_RESULT_BYTES);
    let cq = FLUX_Q8_MATMUL_DP4A_ADLS_CPP_ABI_CONTRACT;
    assert!(matches!(cq.validate(), Ok(())));
    assert!(matches!(FLUX_Q8_MATMUL_DP4A_RPLS_CONTRACT.validate(), Ok(())));
    assert!(cq.simd_width == 16 && cq.scratch_bytes == 0 && cq.slm_bytes == 0);
    assert!(cq.cross_thread_data_bytes == 96 && cq.per_thread_data_bytes == 96);
    assert!(cq.bindings.len() == 3 && cq.payload_args.len() == 6);
    let cc = FLUX_CONV3X3_F16_ADLS_CPP_ABI_CONTRACT;
    assert!(matches!(cc.validate(), Ok(())));
    assert!(matches!(FLUX_CONV3X3_F16_RPLS_CONTRACT.validate(), Ok(())));
    assert!(cc.simd_width == 16 && cc.scratch_bytes == 0 && cc.slm_bytes == 0);
    assert!(cc.cross_thread_data_bytes == 96 && cc.per_thread_data_bytes == 96);
    assert!(cc.bindings.len() == 4 && cc.payload_args.len() == 9);
};

#[allow(clippy::too_many_arguments)]
fn encode_flux_q8_matmul_batch(
    resources: FluxComputeResources,
    tiles_offset: usize,
    lhs_offset: usize,
    out_offset: usize,
    tiles_bytes: usize,
    lhs_bytes: usize,
    out_bytes: usize,
    m: u32,
    kb: u32,
    n: u32,
) -> bool {
    let state = resources.state;
    let upload = resources.upload;
    let contract = FLUX_Q8_MATMUL_DP4A_ADLS_CPP_ABI_CONTRACT;
    let group_x = n / 16;
    let group_y = m.div_ceil(4);
    if group_x == 0 || group_y == 0 {
        return false;
    }

    unsafe {
        core::ptr::write_bytes(state.batch_virt, 0, DIRECT_RCS_BATCH_BYTES);
        core::ptr::write_bytes(state.result_virt, 0, DIRECT_RCS_RESULT_BYTES);
    }
    if !direct_rcs_write_interface_descriptor_at(
        state,
        FLUX_ATTN_IDD,
        FLUX_ATTN_BINDING,
        contract.entry_offset as u64,
        contract.bindings.len() as u32,
        contract.cross_thread_data_bytes / 32,
    ) {
        return false;
    }

    let regions = [
        (tiles_offset, tiles_bytes),
        (lhs_offset, lhs_bytes),
        (out_offset, out_bytes),
    ];
    for (index, (offset, bytes)) in regions.into_iter().enumerate() {
        let surface = FLUX_ATTN_SURFACES + index * 64;
        let gpu_va = FLUX_FLASH_ATTN_ARENA_GPU + offset as u64;
        if !direct_rcs_write_buffer_surface_state(state, surface, gpu_va, bytes) {
            return false;
        }
        unsafe {
            core::ptr::write_volatile(
                state.batch_virt.add(FLUX_ATTN_BINDING + index * 4).cast::<u32>(),
                surface as u32,
            );
            core::ptr::write_unaligned(
                state
                    .batch_virt
                    .add(FLUX_ATTN_PAYLOAD + contract.payload_args[index].offset_bytes as usize)
                    .cast::<u64>(),
                gpu_va,
            );
        }
    }

    unsafe {
        let payload = state.batch_virt.add(FLUX_ATTN_PAYLOAD).cast::<u32>();
        core::ptr::write_volatile(payload.add(3), 16);
        core::ptr::write_volatile(payload.add(4), 1);
        core::ptr::write_volatile(payload.add(5), 1);
        core::ptr::write_volatile(payload.add(14), m);
        core::ptr::write_volatile(payload.add(15), kb);
        core::ptr::write_volatile(payload.add(16), n);

        let ids = state
            .batch_virt
            .add(FLUX_ATTN_PAYLOAD + contract.cross_thread_data_bytes as usize)
            .cast::<u16>();
        for lane in 0..16 {
            core::ptr::write_volatile(ids.add(lane), lane as u16);
        }
    }

    let batch_len = DIRECT_RCS_BATCH_BYTES / core::mem::size_of::<u32>();
    let batch = unsafe { core::slice::from_raw_parts_mut(state.batch_virt as *mut u32, batch_len) };
    let mut cursor = 0usize;
    let mut ok = true;
    ok &= direct_rcs_push_compute_3d_entry(
        batch,
        &mut cursor,
        (1 << 9) | (1 << 11),
        PIPE_CONTROL_RENDER_TARGET_CACHE_FLUSH | PIPE_CONTROL_CS_STALL | 1,
        (1 << 9) | (1 << 11),
        PIPE_CONTROL_RENDER_TARGET_CACHE_FLUSH | PIPE_CONTROL_CS_STALL,
    );
    ok &= direct_rcs_push_state_base_address(
        batch,
        &mut cursor,
        state.gpu_va.batch,
        state.gpu_va.batch,
        upload.gpu,
    );
    ok &= direct_rcs_push_pipe_control(batch, &mut cursor, PIPE_CONTROL_INVALIDATE_BITS);
    ok &= direct_rcs_push(batch, &mut cursor, PIPELINE_SELECT_GPGPU);
    ok &= direct_rcs_push_pipe_control_full(batch, &mut cursor, 1 << 9, PIPE_CONTROL_CS_STALL);
    ok &= direct_rcs_push(batch, &mut cursor, MEDIA_VFE_STATE_CMD);
    ok &= direct_rcs_push(batch, &mut cursor, 0);
    ok &= direct_rcs_push(batch, &mut cursor, 0);
    ok &= direct_rcs_push(batch, &mut cursor, GPGPU_VFE_DW3_UOS);
    ok &= direct_rcs_push(batch, &mut cursor, 0);
    ok &= direct_rcs_push(batch, &mut cursor, GPGPU_VFE_DW5_UOS);
    ok &= direct_rcs_push(batch, &mut cursor, 0);
    ok &= direct_rcs_push(batch, &mut cursor, 0);
    ok &= direct_rcs_push(batch, &mut cursor, 0);
    ok &= direct_rcs_push(batch, &mut cursor, MEDIA_INTERFACE_DESCRIPTOR_LOAD_CMD);
    ok &= direct_rcs_push(batch, &mut cursor, 0);
    ok &= direct_rcs_push(batch, &mut cursor, 32);
    ok &= direct_rcs_push(batch, &mut cursor, FLUX_ATTN_IDD as u32);
    ok &= direct_rcs_push_store_marker_at(batch, &mut cursor, state.gpu_va.result, 0, 0x464C_5137);
    ok &= direct_rcs_push_gpgpu_walker_2d(
        batch,
        &mut cursor,
        FLUX_ATTN_PAYLOAD,
        (contract.cross_thread_data_bytes + contract.per_thread_data_bytes) as usize,
        group_x,
        group_y,
        GPGPU_WALKER_SIMD16_MASK,
    );
    ok &= direct_rcs_push(batch, &mut cursor, MEDIA_STATE_FLUSH_CMD);
    ok &= direct_rcs_push(batch, &mut cursor, 0);
    ok &= direct_rcs_push_gpgpu_dispatch_epilogue(
        batch,
        &mut cursor,
        state.gpu_va.result,
        FLUX_Q8_POST_MARKER_SLOT,
        FLUX_Q8_POST_MARKER,
    );
    if !ok || cursor * core::mem::size_of::<u32>() > FLUX_ATTN_IDD {
        return false;
    }

    super::dma_flush(state.batch_virt, DIRECT_RCS_BATCH_BYTES);
    super::dma_flush(state.result_virt, DIRECT_RCS_RESULT_BYTES);
    true
}

#[allow(clippy::too_many_arguments)]
fn encode_flux_conv3x3_batch(
    resources: FluxComputeResources,
    inp_offset: usize,
    weights_offset: usize,
    bias_offset: usize,
    out_offset: usize,
    inp_bytes: usize,
    weights_bytes: usize,
    bias_bytes: usize,
    out_bytes: usize,
    c_in: u32,
    c_out: u32,
    h: u32,
    w: u32,
    has_bias: u32,
) -> bool {
    let state = resources.state;
    let upload = resources.upload;
    let contract = FLUX_CONV3X3_F16_ADLS_CPP_ABI_CONTRACT;
    let group_x = w.div_ceil(16);
    let group_y = h;
    let group_z = c_out.div_ceil(4);
    if group_x == 0 || group_y == 0 || group_z == 0 {
        return false;
    }

    unsafe {
        core::ptr::write_bytes(state.batch_virt, 0, DIRECT_RCS_BATCH_BYTES);
        core::ptr::write_bytes(state.result_virt, 0, DIRECT_RCS_RESULT_BYTES);
    }
    if !direct_rcs_write_interface_descriptor_at(
        state,
        FLUX_ATTN_IDD,
        FLUX_ATTN_BINDING,
        contract.entry_offset as u64,
        contract.bindings.len() as u32,
        contract.cross_thread_data_bytes / 32,
    ) {
        return false;
    }

    let regions = [
        (inp_offset, inp_bytes),
        (weights_offset, weights_bytes),
        (bias_offset, bias_bytes),
        (out_offset, out_bytes),
    ];
    for (index, (offset, bytes)) in regions.into_iter().enumerate() {
        let surface = FLUX_ATTN_SURFACES + index * 64;
        let gpu_va = FLUX_FLASH_ATTN_ARENA_GPU + offset as u64;
        if !direct_rcs_write_buffer_surface_state(state, surface, gpu_va, bytes) {
            return false;
        }
        unsafe {
            core::ptr::write_volatile(
                state.batch_virt.add(FLUX_ATTN_BINDING + index * 4).cast::<u32>(),
                surface as u32,
            );
            core::ptr::write_unaligned(
                state
                    .batch_virt
                    .add(FLUX_ATTN_PAYLOAD + contract.payload_args[index].offset_bytes as usize)
                    .cast::<u64>(),
                gpu_va,
            );
        }
    }

    unsafe {
        let payload = state.batch_virt.add(FLUX_ATTN_PAYLOAD).cast::<u32>();
        core::ptr::write_volatile(payload.add(3), 16);
        core::ptr::write_volatile(payload.add(4), 1);
        core::ptr::write_volatile(payload.add(5), 1);
        core::ptr::write_volatile(payload.add(16), c_in);
        core::ptr::write_volatile(payload.add(17), c_out);
        core::ptr::write_volatile(payload.add(18), h);
        core::ptr::write_volatile(payload.add(19), w);
        core::ptr::write_volatile(payload.add(20), has_bias);
        // buffer_offset args for arg 0 and arg 1 at offsets 84 and 88 bytes (zero).
        core::ptr::write_volatile(payload.add(21), 0);
        core::ptr::write_volatile(payload.add(22), 0);

        let ids = state
            .batch_virt
            .add(FLUX_ATTN_PAYLOAD + contract.cross_thread_data_bytes as usize)
            .cast::<u16>();
        for lane in 0..16 {
            core::ptr::write_volatile(ids.add(lane), lane as u16);
        }
    }

    let batch_len = DIRECT_RCS_BATCH_BYTES / core::mem::size_of::<u32>();
    let batch = unsafe { core::slice::from_raw_parts_mut(state.batch_virt as *mut u32, batch_len) };
    let mut cursor = 0usize;
    let mut ok = true;
    ok &= direct_rcs_push_compute_3d_entry(
        batch,
        &mut cursor,
        (1 << 9) | (1 << 11),
        PIPE_CONTROL_RENDER_TARGET_CACHE_FLUSH | PIPE_CONTROL_CS_STALL | 1,
        (1 << 9) | (1 << 11),
        PIPE_CONTROL_RENDER_TARGET_CACHE_FLUSH | PIPE_CONTROL_CS_STALL,
    );
    ok &= direct_rcs_push_state_base_address(
        batch,
        &mut cursor,
        state.gpu_va.batch,
        state.gpu_va.batch,
        upload.gpu,
    );
    ok &= direct_rcs_push_pipe_control(batch, &mut cursor, PIPE_CONTROL_INVALIDATE_BITS);
    ok &= direct_rcs_push(batch, &mut cursor, PIPELINE_SELECT_GPGPU);
    ok &= direct_rcs_push_pipe_control_full(batch, &mut cursor, 1 << 9, PIPE_CONTROL_CS_STALL);
    ok &= direct_rcs_push(batch, &mut cursor, MEDIA_VFE_STATE_CMD);
    ok &= direct_rcs_push(batch, &mut cursor, 0);
    ok &= direct_rcs_push(batch, &mut cursor, 0);
    ok &= direct_rcs_push(batch, &mut cursor, GPGPU_VFE_DW3_UOS);
    ok &= direct_rcs_push(batch, &mut cursor, 0);
    ok &= direct_rcs_push(batch, &mut cursor, GPGPU_VFE_DW5_UOS);
    ok &= direct_rcs_push(batch, &mut cursor, 0);
    ok &= direct_rcs_push(batch, &mut cursor, 0);
    ok &= direct_rcs_push(batch, &mut cursor, 0);
    ok &= direct_rcs_push(batch, &mut cursor, MEDIA_INTERFACE_DESCRIPTOR_LOAD_CMD);
    ok &= direct_rcs_push(batch, &mut cursor, 0);
    ok &= direct_rcs_push(batch, &mut cursor, 32);
    ok &= direct_rcs_push(batch, &mut cursor, FLUX_ATTN_IDD as u32);
    ok &= direct_rcs_push_store_marker_at(batch, &mut cursor, state.gpu_va.result, 0, 0x464C_4332);
    ok &= direct_rcs_push_gpgpu_walker_3d(
        batch,
        &mut cursor,
        FLUX_ATTN_PAYLOAD,
        (contract.cross_thread_data_bytes + contract.per_thread_data_bytes) as usize,
        group_x,
        group_y,
        group_z,
        GPGPU_WALKER_SIMD16_MASK,
    );
    ok &= direct_rcs_push(batch, &mut cursor, MEDIA_STATE_FLUSH_CMD);
    ok &= direct_rcs_push(batch, &mut cursor, 0);
    ok &= direct_rcs_push_gpgpu_dispatch_epilogue(
        batch,
        &mut cursor,
        state.gpu_va.result,
        FLUX_CONV_POST_MARKER_SLOT,
        FLUX_CONV_POST_MARKER,
    );
    if !ok || cursor * core::mem::size_of::<u32>() > FLUX_ATTN_IDD {
        return false;
    }

    super::dma_flush(state.batch_virt, DIRECT_RCS_BATCH_BYTES);
    super::dma_flush(state.result_virt, DIRECT_RCS_RESULT_BYTES);
    true
}

#[derive(Clone, Copy)]
struct ValidatedFluxDesc {
    op: u32,
    offs: [usize; 4],
    bytes: [usize; 4],
    p0: u32,
    p1: u32,
    p2: u32,
    p3: u32,
    p4: u32,
}

fn encode_flux_batch(
    state: DirectRcsState,
    attn_gpu: u64,
    q8_gpu: u64,
    conv_gpu: u64,
    descs: &[ValidatedFluxDesc],
    marker: u32,
) -> bool {
    if descs.is_empty() || descs.len() > FLUX_BATCH_MAX_DESCS {
        return false;
    }

    unsafe {
        core::ptr::write_bytes(state.result_virt, 0, 64);
    }

    let batch_len = DIRECT_RCS_BATCH_BYTES / core::mem::size_of::<u32>();
    let batch = unsafe { core::slice::from_raw_parts_mut(state.batch_virt as *mut u32, batch_len) };
    let mut cursor = 0usize;
    let mut ok = true;
    ok &= direct_rcs_push_compute_3d_entry(
        batch,
        &mut cursor,
        (1 << 9) | (1 << 11),
        PIPE_CONTROL_RENDER_TARGET_CACHE_FLUSH | PIPE_CONTROL_CS_STALL | 1,
        (1 << 9) | (1 << 11),
        PIPE_CONTROL_RENDER_TARGET_CACHE_FLUSH | PIPE_CONTROL_CS_STALL,
    );

    let mut prev_op = 0u32;
    let mut state_off = FLUX_BATCH_STATE_BASE;
    for (idx, d) in descs.iter().enumerate() {
        let (contract, kernel_gpu, n_regions, is_3d, group_x, group_y, group_z, group_threads) = match d.op {
            v::vgpu::FLUX_COMPUTE_OP_FLASH_ATTN_F32 => {
                let q_per_grp = FLUX_FLASH_ATTN_Q_TRIPLES_PER_GROUP.saturating_mul(3);
                let gx = d.p1.div_ceil(q_per_grp);
                let gy = d.p0;
                if gx == 0 || gy == 0 || gx.saturating_mul(gy) > 4096 {
                    return false;
                }
                (
                    FLUX_FLASH_ATTN_F32_ADLS_CPP_ABI_CONTRACT,
                    attn_gpu,
                    4usize,
                    false,
                    gx,
                    gy,
                    1u32,
                    FLUX_FLASH_ATTN_GROUP_THREADS,
                )
            }
            v::vgpu::FLUX_COMPUTE_OP_Q8_MATMUL_DP4A => {
                let gx = d.p2 / 16;
                let gy = d.p0.div_ceil(4);
                if gx == 0 || gy == 0 {
                    return false;
                }
                (
                    FLUX_Q8_MATMUL_DP4A_ADLS_CPP_ABI_CONTRACT,
                    q8_gpu,
                    3usize,
                    false,
                    gx,
                    gy,
                    1u32,
                    GPGPU_WALKER_GROUP_THREADS,
                )
            }
            v::vgpu::FLUX_COMPUTE_OP_CONV3X3_F16 => {
                let gx = d.p3.div_ceil(16);
                let gy = d.p2;
                let gz = d.p1.div_ceil(4);
                if gx == 0 || gy == 0 || gz == 0 {
                    return false;
                }
                (
                    FLUX_CONV3X3_F16_ADLS_CPP_ABI_CONTRACT,
                    conv_gpu,
                    4usize,
                    true,
                    gx,
                    gy,
                    gz,
                    GPGPU_WALKER_GROUP_THREADS,
                )
            }
            _ => return false,
        };

        let indirect_bytes = contract.cross_thread_data_bytes as usize
            + group_threads as usize * contract.per_thread_data_bytes as usize;
        let desc_state_bytes =
            FLUX_BATCH_STATE_HEADER_BYTES + indirect_bytes.next_multiple_of(64);
        if state_off + desc_state_bytes > 0x10000 {
            return false;
        }
        let base = state_off;
        state_off += desc_state_bytes;
        let idd_off = base;
        let binding_off = base + 64;
        let surfaces_off = base + 128;
        let payload_off = base + FLUX_BATCH_STATE_HEADER_BYTES;

        unsafe {
            core::ptr::write_bytes(state.batch_virt.add(base), 0, desc_state_bytes);
        }

        if !direct_rcs_write_interface_descriptor_with_group_at(
            state,
            idd_off,
            binding_off,
            contract.entry_offset as u64,
            n_regions as u32,
            contract.cross_thread_data_bytes / 32,
            group_threads,
            contract.slm_bytes,
            contract.slm_bytes > 0,
        ) {
            return false;
        }

        for r in 0..n_regions {
            let surface = surfaces_off + r * 64;
            let gpu_va = FLUX_FLASH_ATTN_ARENA_GPU + d.offs[r] as u64;
            if !direct_rcs_write_buffer_surface_state(state, surface, gpu_va, d.bytes[r]) {
                return false;
            }
            unsafe {
                core::ptr::write_volatile(
                    state.batch_virt.add(binding_off + r * 4).cast::<u32>(),
                    surface as u32,
                );
                core::ptr::write_unaligned(
                    state
                        .batch_virt
                        .add(payload_off + contract.payload_args[r].offset_bytes as usize)
                        .cast::<u64>(),
                    gpu_va,
                );
            }
        }

        unsafe {
            let payload = state.batch_virt.add(payload_off).cast::<u32>();
            core::ptr::write_volatile(payload.add(3), 16);
            core::ptr::write_volatile(payload.add(4), group_threads);
            core::ptr::write_volatile(payload.add(5), 1);
            match d.op {
                v::vgpu::FLUX_COMPUTE_OP_FLASH_ATTN_F32 => {
                    core::ptr::write_volatile(payload.add(16), d.p0); // heads
                    core::ptr::write_volatile(payload.add(17), d.p1); // seq_len
                    core::ptr::write_volatile(payload.add(18), FLUX_FLASH_ATTN_Q_TRIPLES_PER_GROUP);
                    core::ptr::write_volatile(payload.add(19), d.p2); // scale_bits
                }
                v::vgpu::FLUX_COMPUTE_OP_Q8_MATMUL_DP4A => {
                    core::ptr::write_volatile(payload.add(14), d.p0); // m
                    core::ptr::write_volatile(payload.add(15), d.p1); // kb
                    core::ptr::write_volatile(payload.add(16), d.p2); // n
                }
                v::vgpu::FLUX_COMPUTE_OP_CONV3X3_F16 => {
                    core::ptr::write_volatile(payload.add(16), d.p0); // c_in
                    core::ptr::write_volatile(payload.add(17), d.p1); // c_out
                    core::ptr::write_volatile(payload.add(18), d.p2); // h
                    core::ptr::write_volatile(payload.add(19), d.p3); // w
                    core::ptr::write_volatile(payload.add(20), d.p4); // has_bias
                    core::ptr::write_volatile(payload.add(21), 0);
                    core::ptr::write_volatile(payload.add(22), 0);
                }
                _ => return false,
            }
            let per_thread = state
                .batch_virt
                .add(payload_off + contract.cross_thread_data_bytes as usize);
            for sg in 0..group_threads {
                let ids = per_thread
                    .add(sg as usize * contract.per_thread_data_bytes as usize)
                    .cast::<u16>();
                for lane in 0..16 {
                    core::ptr::write_volatile(ids.add(lane), lane as u16);
                    if group_threads > 1 {
                        core::ptr::write_volatile(ids.add(16 + lane), sg as u16);
                    }
                }
            }
        }

        if idx > 0 {
            ok &= direct_rcs_push(batch, &mut cursor, MEDIA_STATE_FLUSH_CMD);
            ok &= direct_rcs_push(batch, &mut cursor, 0);
            ok &= direct_rcs_push_pipe_control(
                batch,
                &mut cursor,
                PIPE_CONTROL_FLUSH_BITS | PIPE_CONTROL_INVALIDATE_BITS | PIPE_CONTROL_CS_STALL,
            );
        }
        if idx == 0 || d.op != prev_op {
            ok &= direct_rcs_push_state_base_address(
                batch,
                &mut cursor,
                state.gpu_va.batch,
                state.gpu_va.batch,
                kernel_gpu,
            );
            ok &= direct_rcs_push_pipe_control(
                batch,
                &mut cursor,
                PIPE_CONTROL_INVALIDATE_BITS | PIPE_CONTROL_CS_STALL,
            );
            ok &= direct_rcs_push(batch, &mut cursor, PIPELINE_SELECT_GPGPU);
            ok &= direct_rcs_push_pipe_control_full(
                batch,
                &mut cursor,
                1 << 9,
                PIPE_CONTROL_CS_STALL,
            );
            ok &= direct_rcs_push(batch, &mut cursor, MEDIA_VFE_STATE_CMD);
            ok &= direct_rcs_push(batch, &mut cursor, 0);
            ok &= direct_rcs_push(batch, &mut cursor, 0);
            ok &= direct_rcs_push(batch, &mut cursor, GPGPU_VFE_DW3_UOS);
            ok &= direct_rcs_push(batch, &mut cursor, 0);
            ok &= direct_rcs_push(batch, &mut cursor, GPGPU_VFE_DW5_UOS);
            ok &= direct_rcs_push(batch, &mut cursor, 0);
            ok &= direct_rcs_push(batch, &mut cursor, 0);
            ok &= direct_rcs_push(batch, &mut cursor, 0);
            prev_op = d.op;
        }
        ok &= direct_rcs_push(batch, &mut cursor, MEDIA_INTERFACE_DESCRIPTOR_LOAD_CMD);
        ok &= direct_rcs_push(batch, &mut cursor, 0);
        ok &= direct_rcs_push(batch, &mut cursor, 32);
        ok &= direct_rcs_push(batch, &mut cursor, idd_off as u32);
        let indirect_bytes = contract.cross_thread_data_bytes as usize
            + group_threads as usize * contract.per_thread_data_bytes as usize;
        if is_3d {
            ok &= direct_rcs_push_gpgpu_walker_3d(
                batch,
                &mut cursor,
                payload_off,
                indirect_bytes,
                group_x,
                group_y,
                group_z,
                GPGPU_WALKER_SIMD16_MASK,
            );
        } else {
            ok &= direct_rcs_push_gpgpu_walker_2d_with_threads(
                batch,
                &mut cursor,
                payload_off,
                indirect_bytes,
                group_x,
                group_y,
                group_threads,
                GPGPU_WALKER_SIMD16_MASK,
            );
        }
    }

    ok &= direct_rcs_push(batch, &mut cursor, MEDIA_STATE_FLUSH_CMD);
    ok &= direct_rcs_push(batch, &mut cursor, 0);
    ok &= direct_rcs_push_gpgpu_dispatch_epilogue(
        batch,
        &mut cursor,
        state.gpu_va.result,
        FLUX_BATCH_POST_MARKER_SLOT,
        marker,
    );
    let cmd_bytes = cursor * core::mem::size_of::<u32>();
    if !ok || cmd_bytes > FLUX_BATCH_STATE_BASE {
        return false;
    }

    super::dma_flush(state.batch_virt, cmd_bytes.next_multiple_of(64));
    super::dma_flush(
        unsafe { state.batch_virt.add(FLUX_BATCH_STATE_BASE) },
        state_off - FLUX_BATCH_STATE_BASE,
    );
    super::dma_flush(state.result_virt, 64);
    true
}
