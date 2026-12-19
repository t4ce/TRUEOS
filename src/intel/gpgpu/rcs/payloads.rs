fn direct_rcs_write_copy_rect_interface_descriptor_at(
    state: DirectRcsState,
    idd_offset: usize,
    binding_table_offset: usize,
    text_offset_bytes: u64,
) -> bool {
    direct_rcs_write_copy_rect_interface_descriptor_at_with_cross_thread_grfs(
        state,
        idd_offset,
        binding_table_offset,
        text_offset_bytes,
        3,
    )
}

fn direct_rcs_write_copy_rect_interface_descriptor_at_with_cross_thread_grfs(
    state: DirectRcsState,
    idd_offset: usize,
    binding_table_offset: usize,
    text_offset_bytes: u64,
    cross_thread_grfs: u32,
) -> bool {
    direct_rcs_write_interface_descriptor_at(
        state,
        idd_offset,
        binding_table_offset,
        text_offset_bytes,
        2,
        cross_thread_grfs,
    )
}

fn direct_rcs_encode_slm_size(slm_bytes: u32) -> Option<u32> {
    // Gen12 INTERFACE_DESCRIPTOR_DATA DW6[20:16]:
    // 0=0K, 1=1K, 2=2K, 3=4K, 4=8K, 5=16K, 6=32K, 7=64K.
    match slm_bytes {
        0 => Some(0),
        1..=1024 => Some(1),
        1025..=2048 => Some(2),
        2049..=4096 => Some(3),
        4097..=8192 => Some(4),
        8193..=16384 => Some(5),
        16385..=32768 => Some(6),
        32769..=65536 => Some(7),
        _ => None,
    }
}

#[allow(clippy::too_many_arguments)]
fn direct_rcs_write_interface_descriptor_with_group_at(
    state: DirectRcsState,
    idd_offset: usize,
    binding_table_offset: usize,
    text_offset_bytes: u64,
    binding_count: u32,
    cross_thread_grfs: u32,
    group_threads: u32,
    slm_bytes: u32,
    barrier_enable: bool,
) -> bool {
    let Some(slm_enc) = direct_rcs_encode_slm_size(slm_bytes) else {
        return false;
    };
    if idd_offset + COPY_RECT_IDD_BYTES > DIRECT_RCS_BATCH_BYTES
        || binding_table_offset >= 0x10000
        || (binding_table_offset & 0x1F) != 0
        || group_threads == 0
        || group_threads > 64
    {
        return false;
    }
    let dw6 = group_threads | (slm_enc << 16) | (u32::from(barrier_enable) << 21);
    let idd = unsafe { state.batch_virt.add(idd_offset) as *mut u32 };
    unsafe {
        core::ptr::write_volatile(idd, text_offset_bytes as u32);
        core::ptr::write_volatile(idd.add(1), 0);
        core::ptr::write_volatile(idd.add(2), IDD_THREAD_PREEMPTION_DISABLE);
        core::ptr::write_volatile(idd.add(3), 0);
        core::ptr::write_volatile(
            idd.add(4),
            (binding_table_offset as u32) | binding_count.min(31),
        );
        core::ptr::write_volatile(idd.add(5), 3 << 16);
        core::ptr::write_volatile(idd.add(6), dw6);
        core::ptr::write_volatile(idd.add(7), cross_thread_grfs);
    }
    true
}

fn direct_rcs_write_interface_descriptor_at(
    state: DirectRcsState,
    idd_offset: usize,
    binding_table_offset: usize,
    text_offset_bytes: u64,
    binding_count: u32,
    cross_thread_grfs: u32,
) -> bool {
    direct_rcs_write_interface_descriptor_with_group_at(
        state,
        idd_offset,
        binding_table_offset,
        text_offset_bytes,
        binding_count,
        cross_thread_grfs,
        GPGPU_WALKER_GROUP_THREADS,
        0,
        false,
    )
}

fn direct_rcs_write_copy_rect_surface_states_at(
    state: DirectRcsState,
    binding_table_offset: usize,
    src_surface_offset: usize,
    dst_surface_offset: usize,
    src_gpu: u64,
    src_bytes: usize,
    dst_gpu: u64,
    dst_bytes: usize,
) -> bool {
    let binding_end = binding_table_offset + 2 * core::mem::size_of::<u32>();
    let surface_bytes = COPY_RECT_SURFACE_STATE_DWORDS * core::mem::size_of::<u32>();
    let src_surface_end = src_surface_offset + surface_bytes;
    let dst_surface_end = dst_surface_offset + surface_bytes;
    if binding_end > DIRECT_RCS_BATCH_BYTES
        || src_surface_end > DIRECT_RCS_BATCH_BYTES
        || dst_surface_end > DIRECT_RCS_BATCH_BYTES
    {
        return false;
    }

    unsafe {
        let binding = state.batch_virt.add(binding_table_offset) as *mut u32;
        core::ptr::write_volatile(binding, src_surface_offset as u32);
        core::ptr::write_volatile(binding.add(1), dst_surface_offset as u32);
    }
    direct_rcs_write_buffer_surface_state(state, src_surface_offset, src_gpu, src_bytes)
        && direct_rcs_write_buffer_surface_state(state, dst_surface_offset, dst_gpu, dst_bytes)
}

fn direct_rcs_write_buffer_surface_state(
    state: DirectRcsState,
    surface_offset: usize,
    gpu: u64,
    target_bytes: usize,
) -> bool {
    direct_rcs_write_buffer_surface_state_with_mocs_index(
        state,
        surface_offset,
        gpu,
        target_bytes,
        RENDER_MOCS_INDEX,
    )
}

fn direct_rcs_write_buffer_surface_state_with_mocs_index(
    state: DirectRcsState,
    surface_offset: usize,
    gpu: u64,
    target_bytes: usize,
    mocs_index: u32,
) -> bool {
    let surface_bytes = COPY_RECT_SURFACE_STATE_DWORDS * core::mem::size_of::<u32>();
    let surface_end = surface_offset + surface_bytes;
    if surface_end > DIRECT_RCS_BATCH_BYTES
        || target_bytes == 0
        || mocs_index > RENDER_MOCS_TABLE_INDEX_MASK
    {
        return false;
    }
    let mocs = direct_rcs_encode_mocs_index(mocs_index);

    let extent = target_bytes.saturating_sub(1);
    let surface_width_minus1 = (extent & 0x7F) as u32;
    let surface_height_minus1 = ((extent >> 7) & 0x3FFF) as u32;
    let surface_depth_minus1 = ((extent >> 21) & 0x7FF) as u32;
    let surface_dword0 = (SURFTYPE_BUFFER << 29) | (SURFACE_FORMAT_RAW << 18);
    let surface_dword2 = (surface_height_minus1 << 16) | surface_width_minus1;
    let surface_dword3 = surface_depth_minus1 << 21;

    unsafe {
        let surface = state.batch_virt.add(surface_offset) as *mut u32;
        for index in 0..COPY_RECT_SURFACE_STATE_DWORDS {
            core::ptr::write_volatile(surface.add(index), 0);
        }
        core::ptr::write_volatile(surface, surface_dword0);
        core::ptr::write_volatile(surface.add(1), mocs << 24);
        core::ptr::write_volatile(surface.add(2), surface_dword2);
        core::ptr::write_volatile(surface.add(3), surface_dword3);
        core::ptr::write_volatile(surface.add(8), gpu as u32);
        core::ptr::write_volatile(surface.add(9), (gpu >> 32) as u32);
    }
    true
}

fn direct_rcs_write_ui4_nv12_frame_payload_at(
    state: DirectRcsState,
    payload_offset: usize,
    params: Ui4Nv12Tile64ToRgba8FrameParams,
) -> bool {
    if payload_offset + UI4_NV12_PRIMARY_INDIRECT_BYTES > DIRECT_RCS_BATCH_BYTES {
        return false;
    }
    unsafe {
        let payload = state.batch_virt.add(payload_offset);
        core::ptr::write_bytes(payload, 0, UI4_NV12_PRIMARY_INDIRECT_BYTES);
        let dwords = payload as *mut u32;
        // The SIMD16 artifact's .ze_info assigns bytes 0..12 to
        // `global_id_offset`, not to global size.  Keep all three components
        // zero: the walker supplies the group dimensions, while the explicit
        // output_width/output_height kernel arguments live at bytes 88/92
        // below.  Feeding the output extent here starts every invocation at
        // (width, height), so the kernel's first bounds check retires every
        // lane without touching the destination even though its completion
        // marker still succeeds.
        core::ptr::write_volatile(dwords.add(3), 16);
        core::ptr::write_volatile(dwords.add(4), 1);
        core::ptr::write_volatile(dwords.add(5), 1);
        core::ptr::write_volatile(dwords.add(8), 16);
        core::ptr::write_volatile(dwords.add(9), 1);
        core::ptr::write_volatile(dwords.add(10), 1);
        core::ptr::write_volatile(dwords.add(12), params.nv12_gpu as u32);
        core::ptr::write_volatile(dwords.add(13), (params.nv12_gpu >> 32) as u32);
        core::ptr::write_volatile(dwords.add(14), params.base_gpu as u32);
        core::ptr::write_volatile(dwords.add(15), (params.base_gpu >> 32) as u32);
        core::ptr::write_volatile(dwords.add(16), params.dst_gpu as u32);
        core::ptr::write_volatile(dwords.add(17), (params.dst_gpu >> 32) as u32);
        core::ptr::write_volatile(dwords.add(18), params.src_pitch_bytes);
        core::ptr::write_volatile(dwords.add(19), params.src_uv_offset);
        core::ptr::write_volatile(dwords.add(20), params.base_pitch_bytes);
        core::ptr::write_volatile(dwords.add(21), params.dst_pitch_bytes);
        core::ptr::write_volatile(dwords.add(22), params.output_width);
        core::ptr::write_volatile(dwords.add(23), params.output_height);
        core::ptr::write_volatile(dwords.add(24), params.content_dst_x);
        core::ptr::write_volatile(dwords.add(25), params.content_dst_y);
        core::ptr::write_volatile(dwords.add(26), params.content_width);
        core::ptr::write_volatile(dwords.add(27), params.content_height);
        core::ptr::write_volatile(dwords.add(28), params.source_x);
        core::ptr::write_volatile(dwords.add(29), params.source_y);
        core::ptr::write_volatile(dwords.add(30), params.colorimetry);

        let local_ids = payload.add(UI4_NV12_PRIMARY_CROSS_THREAD_BYTES) as *mut u16;
        for lane in 0..16usize {
            core::ptr::write_volatile(local_ids.add(lane), lane as u16);
            core::ptr::write_volatile(local_ids.add(16 + lane), 0);
            core::ptr::write_volatile(local_ids.add(32 + lane), 0);
        }
    }
    true
}

fn direct_rcs_write_copy_rect_payload_at(
    state: DirectRcsState,
    payload_offset: usize,
    params: CopyRectRgba8Params,
) -> bool {
    direct_rcs_write_copy_rect_payload_with_texture_at(state, payload_offset, params, None)
}

fn direct_rcs_write_copy_rect_payload_with_texture_at(
    state: DirectRcsState,
    payload_offset: usize,
    params: CopyRectRgba8Params,
    texture_gpu: Option<u64>,
) -> bool {
    let cross_thread_bytes = if texture_gpu.is_some() {
        BFLY_SMOKE_HISTORY_CROSS_THREAD_BYTES
    } else {
        COPY_RECT_CROSS_THREAD_BYTES
    };
    let indirect_bytes = cross_thread_bytes + COPY_RECT_PER_THREAD_BYTES;
    if payload_offset + indirect_bytes > DIRECT_RCS_BATCH_BYTES {
        return false;
    }

    unsafe {
        let payload = state.batch_virt.add(payload_offset);
        core::ptr::write_bytes(payload, 0, indirect_bytes);
        let dwords = payload as *mut u32;
        core::ptr::write_volatile(dwords.add(3), 16);
        core::ptr::write_volatile(dwords.add(4), 1);
        core::ptr::write_volatile(dwords.add(5), 1);
        core::ptr::write_volatile(dwords.add(8), 16);
        core::ptr::write_volatile(dwords.add(9), 1);
        core::ptr::write_volatile(dwords.add(10), 1);
        core::ptr::write_volatile(dwords.add(12), params.src_gpu as u32);
        core::ptr::write_volatile(dwords.add(13), (params.src_gpu >> 32) as u32);
        core::ptr::write_volatile(dwords.add(14), params.dst_gpu as u32);
        core::ptr::write_volatile(dwords.add(15), (params.dst_gpu >> 32) as u32);
        let values = if let Some(texture_gpu) = texture_gpu {
            // IGC places all three pointers before the scalar arguments.
            // The page-aligned R8 binding has buffer_offset=0 at byte 104.
            core::ptr::write_volatile(dwords.add(16), texture_gpu as u32);
            core::ptr::write_volatile(dwords.add(17), (texture_gpu >> 32) as u32);
            dwords.add(18)
        } else {
            dwords.add(16)
        };
        core::ptr::write_volatile(values, params.src_pitch_bytes);
        core::ptr::write_volatile(values.add(1), params.dst_pitch_bytes);
        core::ptr::write_volatile(values.add(2), params.src_x);
        core::ptr::write_volatile(values.add(3), params.src_y);
        core::ptr::write_volatile(values.add(4), params.dst_x);
        core::ptr::write_volatile(values.add(5), params.dst_y);
        core::ptr::write_volatile(values.add(6), params.width);
        core::ptr::write_volatile(values.add(7), params.height);

        let local_ids = payload.add(cross_thread_bytes) as *mut u16;
        for lane in 0..16usize {
            core::ptr::write_volatile(local_ids.add(lane), lane as u16);
            core::ptr::write_volatile(local_ids.add(16 + lane), 0);
            core::ptr::write_volatile(local_ids.add(32 + lane), 0);
        }
    }
    true
}


fn direct_rcs_write_skybox_sample_rgb565_payload_at(
    state: DirectRcsState,
    payload_offset: usize,
    params: SkyboxSampleRgb565Params,
) -> bool {
    if payload_offset + SKYBOX_SAMPLE_INDIRECT_BYTES > DIRECT_RCS_BATCH_BYTES {
        return false;
    }

    unsafe {
        let payload = state.batch_virt.add(payload_offset);
        core::ptr::write_bytes(payload, 0, SKYBOX_SAMPLE_INDIRECT_BYTES);
        let dwords = payload as *mut u32;
        core::ptr::write_volatile(dwords.add(3), 16);
        core::ptr::write_volatile(dwords.add(4), 1);
        core::ptr::write_volatile(dwords.add(5), 1);
        core::ptr::write_volatile(dwords.add(8), 16);
        core::ptr::write_volatile(dwords.add(9), 1);
        core::ptr::write_volatile(dwords.add(10), 1);
        core::ptr::write_volatile(dwords.add(12), params.sky_gpu as u32);
        core::ptr::write_volatile(dwords.add(13), (params.sky_gpu >> 32) as u32);
        core::ptr::write_volatile(dwords.add(14), params.dst_gpu as u32);
        core::ptr::write_volatile(dwords.add(15), (params.dst_gpu >> 32) as u32);
        core::ptr::write_volatile(dwords.add(16), params.sky_pitch_bytes);
        core::ptr::write_volatile(dwords.add(17), params.sky_width);
        core::ptr::write_volatile(dwords.add(18), params.sky_height);
        core::ptr::write_volatile(dwords.add(19), params.dst_pitch_bytes);
        core::ptr::write_volatile(dwords.add(20), params.dst_width);
        core::ptr::write_volatile(dwords.add(21), params.dst_height);
        core::ptr::write_volatile(dwords.add(22), params.rect_x);
        core::ptr::write_volatile(dwords.add(23), params.rect_y);
        core::ptr::write_volatile(dwords.add(24), params.rect_width);
        core::ptr::write_volatile(dwords.add(25), params.rect_height);
        core::ptr::write_volatile(dwords.add(26), params.right_x.to_bits());
        core::ptr::write_volatile(dwords.add(27), params.right_y.to_bits());
        core::ptr::write_volatile(dwords.add(28), params.right_z.to_bits());
        core::ptr::write_volatile(dwords.add(29), params.up_x.to_bits());
        core::ptr::write_volatile(dwords.add(30), params.up_y.to_bits());
        core::ptr::write_volatile(dwords.add(31), params.up_z.to_bits());
        core::ptr::write_volatile(dwords.add(32), params.forward_x.to_bits());
        core::ptr::write_volatile(dwords.add(33), params.forward_y.to_bits());
        core::ptr::write_volatile(dwords.add(34), params.forward_z.to_bits());
        core::ptr::write_volatile(dwords.add(35), params.aspect_tan_half_fov_y.to_bits());
        core::ptr::write_volatile(dwords.add(36), params.tan_half_fov_y.to_bits());

        let local_ids = payload.add(SKYBOX_SAMPLE_CROSS_THREAD_BYTES) as *mut u16;
        for lane in 0..16usize {
            core::ptr::write_volatile(local_ids.add(lane), lane as u16);
            core::ptr::write_volatile(local_ids.add(16 + lane), 0);
            core::ptr::write_volatile(local_ids.add(32 + lane), 0);
        }
    }
    true
}
