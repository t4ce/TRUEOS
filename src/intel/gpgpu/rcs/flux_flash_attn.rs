const FLUX_ATTN_IDD: usize = 1024;
const FLUX_ATTN_BINDING: usize = 1088;
const FLUX_ATTN_SURFACES: usize = 1152;
const FLUX_ATTN_PAYLOAD: usize = 1536;
const FLUX_ATTN_POST_MARKER: u32 = 0x464C_5841;
const FLUX_ATTN_POST_MARKER_SLOT: usize = 2;

const _: () = {
    assert!(FLUX_ATTN_POST_MARKER_SLOT & 1 == 0);
    let c = FLUX_FLASH_ATTN_F32_ADLS_CPP_ABI_CONTRACT;
    assert!(matches!(c.validate(), Ok(())));
    assert!(matches!(FLUX_FLASH_ATTN_F32_RPLS_CPP_ABI_CONTRACT.validate(), Ok(())));
    assert!(c.simd_width == 16 && c.scratch_bytes == 0 && c.slm_bytes == 8192);
    assert!(c.cross_thread_data_bytes == 96 && c.per_thread_data_bytes == 96);
    assert!(c.bindings.len() == 4 && c.payload_args.len() == 8);
    let mut i = 0;
    while i < 4 {
        assert!(c.bindings[i].arg_index as usize == i && c.bindings[i].bti as usize == i);
        assert!(c.payload_args[i].offset_bytes == 32 + i as u32 * 8);
        assert!(c.payload_args[i].size_bytes == 8);
        i += 1;
    }
    assert!(c.payload_args[4].offset_bytes == 64 && c.payload_args[4].size_bytes == 4);
    assert!(c.payload_args[5].offset_bytes == 68 && c.payload_args[5].size_bytes == 4);
    assert!(c.payload_args[6].offset_bytes == 72 && c.payload_args[6].size_bytes == 4);
    assert!(c.payload_args[7].offset_bytes == 76 && c.payload_args[7].size_bytes == 4);
};

#[allow(clippy::too_many_arguments)]
fn encode_flux_flash_attn_batch(
    resources: FluxFlashAttnResources,
    q_offset: usize,
    k_offset: usize,
    v_offset: usize,
    out_offset: usize,
    in_bytes: usize,
    out_bytes: usize,
    heads: u32,
    seq_len: u32,
    q_triples_per_group: u32,
    scale: f32,
) -> bool {
    let state = resources.state;
    let upload = resources.upload;
    let contract = FLUX_FLASH_ATTN_F32_ADLS_CPP_ABI_CONTRACT;
    if heads == 0 || seq_len == 0 || q_triples_per_group == 0 {
        return false;
    }
    let queries_per_group = q_triples_per_group.saturating_mul(3);
    let groups_q = seq_len.div_ceil(queries_per_group);
    if groups_q == 0 || groups_q.saturating_mul(heads) > 4096 {
        return false;
    }

    unsafe {
        core::ptr::write_bytes(state.batch_virt, 0, DIRECT_RCS_BATCH_BYTES);
        core::ptr::write_bytes(state.result_virt, 0, DIRECT_RCS_RESULT_BYTES);
    }
    if !direct_rcs_write_interface_descriptor_with_group_at(
        state,
        FLUX_ATTN_IDD,
        FLUX_ATTN_BINDING,
        contract.entry_offset as u64,
        contract.bindings.len() as u32,
        contract.cross_thread_data_bytes / 32,
        FLUX_FLASH_ATTN_GROUP_THREADS,
        contract.slm_bytes,
        true,
    ) {
        return false;
    }

    let regions = [
        (q_offset, in_bytes),
        (k_offset, in_bytes),
        (v_offset, in_bytes),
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
        // Implicit LocalSize at offset 12 bytes (dword 3..6) = [16, 4, 1]
        core::ptr::write_volatile(payload.add(3), 16);
        core::ptr::write_volatile(payload.add(4), FLUX_FLASH_ATTN_GROUP_THREADS);
        core::ptr::write_volatile(payload.add(5), 1);
        // Scalar args at offsets 64, 68, 72, 76 bytes (dwords 16, 17, 18, 19)
        core::ptr::write_volatile(payload.add(16), heads);
        core::ptr::write_volatile(payload.add(17), seq_len);
        core::ptr::write_volatile(payload.add(18), q_triples_per_group);
        core::ptr::write_volatile(payload.add(19), scale.to_bits());

        let per_thread = state
            .batch_virt
            .add(FLUX_ATTN_PAYLOAD + contract.cross_thread_data_bytes as usize);
        for sg in 0..FLUX_FLASH_ATTN_GROUP_THREADS {
            let ids = per_thread
                .add(sg as usize * contract.per_thread_data_bytes as usize)
                .cast::<u16>();
            for lane in 0..16 {
                core::ptr::write_volatile(ids.add(lane), lane as u16);      // r1: local_id(0)
                core::ptr::write_volatile(ids.add(16 + lane), sg as u16);   // r2: local_id(1)
            }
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
    ok &= direct_rcs_push_store_marker_at(batch, &mut cursor, state.gpu_va.result, 0, 0x464C_5840);
    let indirect_bytes = contract.cross_thread_data_bytes as usize
        + FLUX_FLASH_ATTN_GROUP_THREADS as usize * contract.per_thread_data_bytes as usize;
    ok &= direct_rcs_push_gpgpu_walker_2d_with_threads(
        batch,
        &mut cursor,
        FLUX_ATTN_PAYLOAD,
        indirect_bytes,
        groups_q,
        heads,
        FLUX_FLASH_ATTN_GROUP_THREADS,
        GPGPU_WALKER_SIMD16_MASK,
    );
    ok &= direct_rcs_push(batch, &mut cursor, MEDIA_STATE_FLUSH_CMD);
    ok &= direct_rcs_push(batch, &mut cursor, 0);
    ok &= direct_rcs_push_gpgpu_dispatch_epilogue(
        batch,
        &mut cursor,
        state.gpu_va.result,
        FLUX_ATTN_POST_MARKER_SLOT,
        FLUX_ATTN_POST_MARKER,
    );
    if !ok || cursor * core::mem::size_of::<u32>() > FLUX_ATTN_IDD {
        return false;
    }

    super::dma_flush(state.batch_virt, DIRECT_RCS_BATCH_BYTES);
    super::dma_flush(state.result_virt, DIRECT_RCS_RESULT_BYTES);
    true
}
