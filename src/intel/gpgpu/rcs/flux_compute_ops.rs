const FLUX_Q8_POST_MARKER: u32 = 0x464C_5138;
const FLUX_Q8_POST_MARKER_SLOT: usize = 4;
const FLUX_CONV_POST_MARKER: u32 = 0x464C_4333;
const FLUX_CONV_POST_MARKER_SLOT: usize = 6;

const _: () = {
    assert!(FLUX_Q8_POST_MARKER_SLOT & 1 == 0);
    assert!(FLUX_CONV_POST_MARKER_SLOT & 1 == 0);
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
