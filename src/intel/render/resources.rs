fn upload_triangle_shader_pipeline(
    warm: RenderWarmState,
    pipeline: &crate::intel::shader::TrianglePipeline,
    draw_rgba: Option<[u8; 4]>,
) -> Result<TriangleShaderLayout, &'static str> {
    upload_triangle_shader_pipeline_at(warm, pipeline, draw_rgba, GPU_VA_DRAW_STATE_BASE, true)
}

/// Upload the proven triangle shaders into a caller-owned state slot.
///
/// Probe callers retain the historical warm-state VA. A persistent scene
/// frame owner supplies a distinct VA per object, allowing all specialized
/// color shaders and fixed-function state to coexist until one batched frame
/// submission has retired.
fn upload_triangle_shader_pipeline_at(
    warm: RenderWarmState,
    pipeline: &crate::intel::shader::TrianglePipeline,
    draw_rgba: Option<[u8; 4]>,
    bo_gpu_base: u64,
    flush_upload: bool,
) -> Result<TriangleShaderLayout, &'static str> {
    let vs = stage_range("vs", pipeline.vs.meta.kernel, pipeline.vs.code)?;
    let ps = stage_range("ps", pipeline.ps.meta.kernel, pipeline.ps.code)?;
    let line_gs_shader = crate::intel::shader::line_adjacency_geometry_shader();
    let mut line_gs = optional_stage_range(
        "line-adjacency-gs", line_gs_shader.meta.kernel, line_gs_shader.code,
    )?;
    let triangle_gs_shader = crate::intel::shader::triangle_adjacency_geometry_shader();
    let mut triangle_gs = optional_stage_range(
        "triangle-adjacency-gs",
        triangle_gs_shader.meta.kernel,
        triangle_gs_shader.code,
    )?;
    let host_simd16_pipeline = crate::intel::shader::triangle_pipeline_simd16();
    let upload_host_ps_pair =
        pipeline.ps.code.as_ptr() == crate::intel::shader::triangle_pipeline().ps.code.as_ptr();
    let host_simd16 = if upload_host_ps_pair {
        Some(stage_range(
            "ps-simd16",
            host_simd16_pipeline.ps.meta.kernel,
            host_simd16_pipeline.ps.code,
        )?)
    } else {
        None
    };

    // Larger material programs must not overlap the optional adjacency
    // kernels' historical offsets. Their packet KSPs use this returned
    // layout, so moving both after the VS/PS preserves every draw contract.
    let mut graphics_end = stage_end(vs.code_offset_bytes, vs.code_size_bytes)
        .ok_or("shader-code-overflow")?
        .max(stage_end(ps.code_offset_bytes, ps.code_size_bytes).ok_or("shader-code-overflow")?);
    if let Some(host) = host_simd16 {
        graphics_end = graphics_end.max(
            stage_end(host.code_offset_bytes, host.code_size_bytes)
                .ok_or("shader-code-overflow")?,
        );
    }
    if graphics_end > line_gs.code_offset_bytes.min(triangle_gs.code_offset_bytes) {
        line_gs.code_offset_bytes =
            crate::intel::align_up(graphics_end, 64).ok_or("shader-code-overflow")?;
        triangle_gs.code_offset_bytes = crate::intel::align_up(
            stage_end(line_gs.code_offset_bytes, line_gs.code_size_bytes)
                .ok_or("shader-code-overflow")?,
            64,
        )
        .ok_or("shader-code-overflow")?;
    }

    if pipeline.vs.meta.kernel.grf_used == 0 {
        return Err("vs-shader-grf-used-zero");
    }
    if pipeline.ps.meta.kernel.grf_used == 0 {
        return Err("ps-shader-grf-used-zero");
    }
    if line_gs_shader.meta.kernel.grf_used == 0 || triangle_gs_shader.meta.kernel.grf_used == 0 {
        return Err("gs-shader-grf-used-zero");
    }
    if pipeline.vs.meta.max_threads == 0 {
        return Err("vs-max-threads-zero");
    }

    if ranges_overlap(
        vs.code_offset_bytes,
        vs.code_size_bytes,
        ps.code_offset_bytes,
        ps.code_size_bytes,
    ) {
        return Err("shader-code-overlap");
    }
    for gs in [line_gs, triangle_gs] {
        if ranges_overlap(
            vs.code_offset_bytes,
            vs.code_size_bytes,
            gs.code_offset_bytes,
            gs.code_size_bytes,
        ) || ranges_overlap(
            ps.code_offset_bytes,
            ps.code_size_bytes,
            gs.code_offset_bytes,
            gs.code_size_bytes,
        ) {
            return Err("shader-gs-code-overlap");
        }
    }
    if ranges_overlap(
        line_gs.code_offset_bytes,
        line_gs.code_size_bytes,
        triangle_gs.code_offset_bytes,
        triangle_gs.code_size_bytes,
    ) {
        return Err("shader-gs-pair-code-overlap");
    }

    let mut used_end = core::cmp::max(
        stage_end(vs.code_offset_bytes, vs.code_size_bytes).ok_or("shader-code-overflow")?,
        stage_end(ps.code_offset_bytes, ps.code_size_bytes).ok_or("shader-code-overflow")?,
    );
    used_end = core::cmp::max(
        used_end,
        core::cmp::max(
            stage_end(line_gs.code_offset_bytes, line_gs.code_size_bytes)
                .ok_or("line-gs-code-overflow")?,
            stage_end(triangle_gs.code_offset_bytes, triangle_gs.code_size_bytes)
                .ok_or("triangle-gs-code-overflow")?,
        ),
    );
    if let Some(host_simd16) = host_simd16 {
        if ranges_overlap(
            ps.code_offset_bytes,
            ps.code_size_bytes,
            host_simd16.code_offset_bytes,
            host_simd16.code_size_bytes,
        ) || ranges_overlap(
            vs.code_offset_bytes,
            vs.code_size_bytes,
            host_simd16.code_offset_bytes,
            host_simd16.code_size_bytes,
        ) {
            return Err("host-ps-pair-code-overlap");
        }
        used_end = core::cmp::max(
            used_end,
            stage_end(host_simd16.code_offset_bytes, host_simd16.code_size_bytes)
                .ok_or("host-ps-pair-code-overflow")?,
        );
    }
    let tessellation_code = if crate::intel::shader::patch_cube::matches(pipeline) {
        if !matches!(warm.device_id, 0xa780 | 0x4680) {
            return Err("cube-tessellation-device");
        }
        Some([
            crate::intel::shader::patch_cube::tess_control(),
            crate::intel::shader::patch_cube::tess_eval(),
        ])
    } else if let Some(program) = crate::intel::shader::bfly_patches::for_pipeline(pipeline) {
        if !crate::intel::shader::bfly_patches_supports_physical_device(
            0x8086,
            warm.device_id,
            warm.revision_id,
        ) {
            return Err("bfly-tessellation-device");
        }
        Some(program.tessellation_code)
    } else {
        None
    };
    let tessellation = if let Some([hs, ds]) = tessellation_code {
        let (offsets, tess_end) = crate::intel::shader::tessellation_upload_layout(
            used_end,
            warm.draw_state_len,
            hs.len() * 4,
            ds.len() * 4,
        )?;
        let mut stages = [TriangleShaderStageLayout {
            code_offset_bytes: 0,
            code_gpu_addr: 0,
            ksp_offset_bytes: 0,
            ksp_gpu_addr: 0,
            code_size_bytes: 0,
        }; 2];
        for (index, code) in [hs, ds].into_iter().enumerate() {
            let offset = offsets[index];
            upload_stage_code(warm.draw_state_virt, offset, code)?;
            stages[index] = TriangleShaderStageLayout {
                code_offset_bytes: offset as u32,
                code_gpu_addr: bo_gpu_base + offset as u64,
                ksp_offset_bytes: 0,
                ksp_gpu_addr: bo_gpu_base + offset as u64,
                code_size_bytes: (code.len() * 4) as u32,
            };
        }
        used_end = tess_end;
        Some(stages)
    } else {
        None
    };
    if used_end > warm.draw_state_len {
        return Err("shader-code-exceeds-state-bo");
    }

    upload_stage_code(warm.draw_state_virt, vs.code_offset_bytes, pipeline.vs.code)?;
    upload_stage_code(warm.draw_state_virt, ps.code_offset_bytes, pipeline.ps.code)?;
    upload_stage_code(warm.draw_state_virt, line_gs.code_offset_bytes, line_gs_shader.code)?;
    upload_stage_code(
        warm.draw_state_virt,
        triangle_gs.code_offset_bytes,
        triangle_gs_shader.code,
    )?;
    if let Some(rgba) = draw_rgba {
        specialize_uploaded_triangle_ps_color(
            warm.draw_state_virt,
            ps.code_offset_bytes,
            pipeline,
            rgba,
        )?;
    }
    if let Some(host_simd16) = host_simd16 {
        upload_stage_code(
            warm.draw_state_virt,
            host_simd16.code_offset_bytes,
            host_simd16_pipeline.ps.code,
        )?;
        if let Some(rgba) = draw_rgba {
            // Both dispatch widths are enabled in 3DSTATE_PS. Specializing
            // only SIMD8 leaves the paired SIMD16 kernel at its baked
            // #0040FFFF color, so whichever fragments land on SIMD16 leak
            // isolated legacy-blue pixels into an otherwise colored draw.
            specialize_uploaded_triangle_ps_color(
                warm.draw_state_virt,
                host_simd16.code_offset_bytes,
                host_simd16_pipeline,
                rgba,
            )?;
        }
    }

    if flush_upload {
        crate::intel::dma_flush(warm.draw_state_virt, used_end);
    }

    let state_region_offset_bytes =
        crate::intel::align_up(used_end, crate::intel::WARM_ALIGN).ok_or("state-region-align")?;
    if state_region_offset_bytes > warm.draw_state_len {
        return Err("state-region-exceeds-state-bo");
    }

    let vs_gpu = bo_gpu_base + vs.code_offset_bytes as u64;
    let ps_gpu = bo_gpu_base + ps.code_offset_bytes as u64;
    let line_gs_gpu = bo_gpu_base + line_gs.code_offset_bytes as u64;
    let triangle_gs_gpu = bo_gpu_base + triangle_gs.code_offset_bytes as u64;

    Ok(TriangleShaderLayout {
        tessellation,
        vs: TriangleShaderStageLayout {
            code_offset_bytes: vs.code_offset_bytes as u32,
            code_gpu_addr: vs_gpu,
            ksp_offset_bytes: pipeline.vs.meta.kernel.ksp_offset_bytes,
            ksp_gpu_addr: vs_gpu + pipeline.vs.meta.kernel.ksp_offset_bytes as u64,
            code_size_bytes: vs.code_size_bytes as u32,
        },
        line_adjacency_gs: TriangleShaderStageLayout {
            code_offset_bytes: line_gs.code_offset_bytes as u32,
            code_gpu_addr: line_gs_gpu,
            ksp_offset_bytes: line_gs_shader.meta.kernel.ksp_offset_bytes,
            ksp_gpu_addr: line_gs_gpu + line_gs_shader.meta.kernel.ksp_offset_bytes as u64,
            code_size_bytes: line_gs.code_size_bytes as u32,
        },
        triangle_adjacency_gs: TriangleShaderStageLayout {
            code_offset_bytes: triangle_gs.code_offset_bytes as u32,
            code_gpu_addr: triangle_gs_gpu,
            ksp_offset_bytes: triangle_gs_shader.meta.kernel.ksp_offset_bytes,
            ksp_gpu_addr: triangle_gs_gpu + triangle_gs_shader.meta.kernel.ksp_offset_bytes as u64,
            code_size_bytes: triangle_gs.code_size_bytes as u32,
        },
        ps: TriangleShaderStageLayout {
            code_offset_bytes: ps.code_offset_bytes as u32,
            code_gpu_addr: ps_gpu,
            ksp_offset_bytes: pipeline.ps.meta.kernel.ksp_offset_bytes,
            ksp_gpu_addr: ps_gpu + pipeline.ps.meta.kernel.ksp_offset_bytes as u64,
            code_size_bytes: ps.code_size_bytes as u32,
        },
        state_region_gpu_addr: bo_gpu_base + state_region_offset_bytes as u64,
        state_region_offset_bytes: state_region_offset_bytes as u32,
        used_bytes: used_end as u32,
    })
}

const TRIANGLE_PS_COLOR_WORDS: [usize; 4] = [1, 3, 5, 7];

fn encode_compacted_float_immediate(component: u8) -> u32 {
    let normalized = component as f32 / u8::MAX as f32;
    // A compacted gfx12 float immediate carries only IEEE-754 bits 31:19.
    // Bits 18:16 are the compacted source/instruction index and must remain
    // `001`; bits 15:0 are instruction encoding. The baked 0.0, 0.25 and 1.0
    // constants all happen to have zeroes in float bits 18:16, which hid this
    // boundary. Copying bits 18:16 from arbitrary RGBA values corrupts the
    // compacted MOV and can stall the pixel backend before PS invocation.
    (normalized.to_bits() & 0xFFF8_0000) | 0x0001_0000
}

#[cfg(test)]
mod compacted_float_immediate_tests {
    use super::{
        TRIANGLE_PS_COLOR_WORDS, encode_compacted_float_immediate,
        specialize_uploaded_triangle_ps_color,
    };

    #[test]
    fn every_rgba_byte_preserves_the_compacted_instruction_fields() {
        for component in u8::MIN..=u8::MAX {
            let normalized = component as f32 / u8::MAX as f32;
            let encoded = encode_compacted_float_immediate(component);
            assert_eq!(encoded & 0xFFF8_0000, normalized.to_bits() & 0xFFF8_0000);
            assert_eq!(encoded & 0x0007_0000, 0x0001_0000);
            assert_eq!(encoded & 0x0000_FFFF, 0);
        }
    }

    #[test]
    fn baked_shader_constants_remain_bit_exact() {
        assert_eq!(encode_compacted_float_immediate(0), 0x0001_0000);
        assert_eq!(encode_compacted_float_immediate(64), 0x3E81_0000);
        assert_eq!(encode_compacted_float_immediate(255), 0x3F81_0000);
    }

    #[test]
    fn both_enabled_pixel_dispatch_widths_receive_the_draw_color() {
        let rgba = [17, 91, 203, 149];
        for pipeline in [
            crate::intel::shader::triangle_pipeline(),
            crate::intel::shader::triangle_pipeline_simd16(),
        ] {
            let mut uploaded = [0u32; 12];
            uploaded.copy_from_slice(pipeline.ps.code);
            specialize_uploaded_triangle_ps_color(
                uploaded.as_mut_ptr() as *mut u8,
                0,
                pipeline,
                rgba,
            )
            .expect("constant-color shader contract");

            for (word_index, component) in TRIANGLE_PS_COLOR_WORDS.into_iter().zip(rgba) {
                assert_eq!(uploaded[word_index], encode_compacted_float_immediate(component));
            }
        }
    }
}

fn specialize_uploaded_triangle_ps_color(
    dst_base: *mut u8,
    ps_offset_bytes: usize,
    pipeline: &crate::intel::shader::TrianglePipeline,
    rgba: [u8; 4],
) -> Result<(), &'static str> {
    let constant_color_pipeline = crate::intel::shader::triangle_pipeline();
    let constant_color_simd16_pipeline = crate::intel::shader::triangle_pipeline_simd16();
    let simd8_contract = pipeline.ps.code.as_ptr() == constant_color_pipeline.ps.code.as_ptr()
        && pipeline.ps.code.len() == 12
        && pipeline.ps.code[0] == 0xA17F_0061
        && pipeline.ps.code[2] == 0xA17C_0061
        && pipeline.ps.code[4] == 0xA17D_0061
        && pipeline.ps.code[6] == 0xA17E_0061
        && pipeline.ps.code[8..] == [0x0003_0132, 0x0000_0004, 0x5800_7F0C, 0x00C4_7C1C];
    let simd16_contract = pipeline.ps.code.as_ptr()
        == constant_color_simd16_pipeline.ps.code.as_ptr()
        && pipeline.ps.code.len() == 12
        && pipeline.ps.code[0] == 0xA07E_0061
        && pipeline.ps.code[2] == 0xA078_0061
        && pipeline.ps.code[4] == 0xA07A_0061
        && pipeline.ps.code[6] == 0xA07C_0061
        && pipeline.ps.code[8..] == [0x0004_0132, 0x0000_0004, 0x5000_7E14, 0x00C4_7834];
    if (!simd8_contract && !simd16_contract)
        || encode_compacted_float_immediate(0) != pipeline.ps.code[1]
        || encode_compacted_float_immediate(64) != pipeline.ps.code[3]
        || encode_compacted_float_immediate(255) != pipeline.ps.code[5]
        || encode_compacted_float_immediate(255) != pipeline.ps.code[7]
    {
        return Err("ps-color-specialization-contract");
    }

    let uploaded = unsafe {
        core::slice::from_raw_parts_mut(
            dst_base.add(ps_offset_bytes) as *mut u32,
            pipeline.ps.code.len(),
        )
    };
    for (word_index, component) in TRIANGLE_PS_COLOR_WORDS.into_iter().zip(rgba) {
        uploaded[word_index] = encode_compacted_float_immediate(component);
    }
    Ok(())
}

#[derive(Copy, Clone)]
struct StageUploadRange {
    code_offset_bytes: usize,
    code_size_bytes: usize,
}

// Normal kernel font/triangle draws must not require app-owned adjacency ISA.
// A requested adjacency draw is rejected by the encoder until its app package
// exists; absent optional stages occupy no upload storage.
fn optional_stage_range(
    stage_name: &'static str,
    meta: crate::intel::shader::ShaderKernelMetadata,
    code: &'static [u32],
) -> Result<StageUploadRange, &'static str> {
    if code.is_empty() {
        Ok(StageUploadRange { code_offset_bytes: 0, code_size_bytes: 0 })
    } else {
        stage_range(stage_name, meta, code)
    }
}

fn stage_range(
    stage_name: &'static str,
    meta: crate::intel::shader::ShaderKernelMetadata,
    code: &'static [u32],
) -> Result<StageUploadRange, &'static str> {
    if meta.code_size_bytes == 0 || code.is_empty() {
        return Err(stage_error(stage_name, "shader-empty"));
    }

    let code_len_bytes = code
        .len()
        .checked_mul(core::mem::size_of::<u32>())
        .ok_or(stage_error(stage_name, "shader-code-len-overflow"))?;
    let declared_size = usize::try_from(meta.code_size_bytes)
        .map_err(|_| stage_error(stage_name, "shader-size-convert"))?;
    if declared_size != code_len_bytes {
        return Err(stage_error(stage_name, "shader-size-mismatch"));
    }

    let code_offset = usize::try_from(meta.code_offset_bytes)
        .map_err(|_| stage_error(stage_name, "shader-offset-convert"))?;
    let code_alignment = usize::try_from(meta.code_alignment_bytes)
        .map_err(|_| stage_error(stage_name, "shader-align-convert"))?;
    if code_alignment == 0 || code_offset % code_alignment != 0 {
        return Err(stage_error(stage_name, "shader-offset-alignment"));
    }

    let ksp_offset = usize::try_from(meta.ksp_offset_bytes)
        .map_err(|_| stage_error(stage_name, "shader-ksp-convert"))?;
    if ksp_offset % 64 != 0 {
        return Err(stage_error(stage_name, "shader-ksp-alignment"));
    }
    if ksp_offset >= declared_size {
        return Err(stage_error(stage_name, "shader-ksp-range"));
    }

    Ok(StageUploadRange {
        code_offset_bytes: code_offset,
        code_size_bytes: declared_size,
    })
}

fn upload_stage_code(
    dst_base: *mut u8,
    offset_bytes: usize,
    code: &'static [u32],
) -> Result<(), &'static str> {
    let len_bytes = code
        .len()
        .checked_mul(core::mem::size_of::<u32>())
        .ok_or("shader-copy-len-overflow")?;
    if len_bytes == 0 {
        return Ok(());
    }

    unsafe {
        core::ptr::copy_nonoverlapping(
            code.as_ptr() as *const u8,
            dst_base.add(offset_bytes),
            len_bytes,
        );
    }
    Ok(())
}

fn shader_word_signature(words: &[u32]) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    for &word in words {
        hash ^= word as u64;
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

fn log_uploaded_triangle_shader_verification(
    warm: RenderWarmState,
    pipeline: &crate::intel::shader::TrianglePipeline,
    shader_layout: TriangleShaderLayout,
    submit_name: &'static str,
    draw_rgba: Option<[u8; 4]>,
) {
    let uploaded_vs = unsafe {
        core::slice::from_raw_parts(
            warm.draw_state_virt
                .add(shader_layout.vs.code_offset_bytes as usize) as *const u32,
            pipeline.vs.code.len(),
        )
    };
    let uploaded_ps = unsafe {
        core::slice::from_raw_parts(
            warm.draw_state_virt
                .add(shader_layout.ps.code_offset_bytes as usize) as *const u32,
            pipeline.ps.code.len(),
        )
    };
    let vs_baked_sig = shader_word_signature(pipeline.vs.code);
    let vs_uploaded_sig = shader_word_signature(uploaded_vs);
    let ps_baked_sig = shader_word_signature(pipeline.ps.code);
    let ps_uploaded_sig = shader_word_signature(uploaded_ps);
    let ps_expected_match = uploaded_ps.iter().enumerate().all(|(index, uploaded)| {
        let expected = draw_rgba
            .and_then(|rgba| {
                TRIANGLE_PS_COLOR_WORDS
                    .iter()
                    .position(|&word_index| word_index == index)
                    .map(|component| encode_compacted_float_immediate(rgba[component]))
            })
            .unwrap_or(pipeline.ps.code[index]);
        *uploaded == expected
    });
    let color_binding = if draw_rgba.is_some() {
        "transient-ps-immediate-specialization"
    } else {
        "baked-ps-constant"
    };
    let vs_first = pipeline.vs.code.first().copied().unwrap_or(0);
    let vs_uploaded_first = uploaded_vs.first().copied().unwrap_or(0);
    let vs_last = pipeline.vs.code.last().copied().unwrap_or(0);
    let vs_uploaded_last = uploaded_vs.last().copied().unwrap_or(0);
    if submit_name == "vs-draw-frontier" {
        intel_render_focus_log!(
            "{} shader-upload-verify note={} vs_match={} vs_baked_sig=0x{:016X} vs_uploaded_sig=0x{:016X} vs_first=0x{:08X}/0x{:08X} vs_last=0x{:08X}/0x{:08X} ps_expected_match={} ps_baked_match={} ps_baked_sig=0x{:016X} ps_uploaded_sig=0x{:016X} color_binding={} rgba={:?}\n",
            submit_name,
            crate::intel::shader::triangle_pipeline_note(),
            (pipeline.vs.code == uploaded_vs) as u8,
            vs_baked_sig,
            vs_uploaded_sig,
            vs_first,
            vs_uploaded_first,
            vs_last,
            vs_uploaded_last,
            ps_expected_match as u8,
            (pipeline.ps.code == uploaded_ps) as u8,
            ps_baked_sig,
            ps_uploaded_sig,
            color_binding,
            draw_rgba,
        );
    } else {
        intel_render_verbose_log!(
            "{} shader-upload-verify note={} vs_match={} vs_baked_sig=0x{:016X} vs_uploaded_sig=0x{:016X} vs_first=0x{:08X}/0x{:08X} vs_last=0x{:08X}/0x{:08X} ps_expected_match={} ps_baked_match={} ps_baked_sig=0x{:016X} ps_uploaded_sig=0x{:016X} color_binding={} rgba={:?}\n",
            submit_name,
            crate::intel::shader::triangle_pipeline_note(),
            (pipeline.vs.code == uploaded_vs) as u8,
            vs_baked_sig,
            vs_uploaded_sig,
            vs_first,
            vs_uploaded_first,
            vs_last,
            vs_uploaded_last,
            ps_expected_match as u8,
            (pipeline.ps.code == uploaded_ps) as u8,
            ps_baked_sig,
            ps_uploaded_sig,
            color_binding,
            draw_rgba,
        );
    }
}

fn stage_end(offset_bytes: usize, size_bytes: usize) -> Option<usize> {
    offset_bytes.checked_add(size_bytes)
}

fn ranges_overlap(a_offset: usize, a_size: usize, b_offset: usize, b_size: usize) -> bool {
    let Some(a_end) = stage_end(a_offset, a_size) else {
        return true;
    };
    let Some(b_end) = stage_end(b_offset, b_size) else {
        return true;
    };
    a_offset < b_end && b_offset < a_end
}

fn stage_error(stage_name: &'static str, reason: &'static str) -> &'static str {
    match (stage_name, reason) {
        ("vs", "shader-empty") => "vs-shader-empty",
        ("vs", "shader-code-len-overflow") => "vs-shader-code-len-overflow",
        ("vs", "shader-size-convert") => "vs-shader-size-convert",
        ("vs", "shader-size-mismatch") => "vs-shader-size-mismatch",
        ("vs", "shader-offset-convert") => "vs-shader-offset-convert",
        ("vs", "shader-align-convert") => "vs-shader-align-convert",
        ("vs", "shader-offset-alignment") => "vs-shader-offset-alignment",
        ("vs", "shader-ksp-convert") => "vs-shader-ksp-convert",
        ("vs", "shader-ksp-alignment") => "vs-shader-ksp-alignment",
        ("vs", "shader-ksp-range") => "vs-shader-ksp-range",
        ("ps", "shader-empty") => "ps-shader-empty",
        ("ps", "shader-code-len-overflow") => "ps-shader-code-len-overflow",
        ("ps", "shader-size-convert") => "ps-shader-size-convert",
        ("ps", "shader-size-mismatch") => "ps-shader-size-mismatch",
        ("ps", "shader-offset-convert") => "ps-shader-offset-convert",
        ("ps", "shader-align-convert") => "ps-shader-align-convert",
        ("ps", "shader-offset-alignment") => "ps-shader-offset-alignment",
        ("ps", "shader-ksp-convert") => "ps-shader-ksp-convert",
        ("ps", "shader-ksp-alignment") => "ps-shader-ksp-alignment",
        ("ps", "shader-ksp-range") => "ps-shader-ksp-range",
        _ => "shader-stage-error",
    }
}

fn prepare_triangle_draw_resources(
    warm: RenderWarmState,
    dst_gpu_addr: u64,
    pitch: usize,
    rect_w: usize,
    rect_h: usize,
) -> Option<TriangleDrawPrep> {
    prepare_triangle_draw_resources_for_geometry(
        warm,
        dst_gpu_addr,
        pitch,
        rect_w,
        rect_h,
        VfPrimitiveGeometry::Canonical,
    )
}

fn prepare_triangle_draw_resources_for_geometry(
    warm: RenderWarmState,
    dst_gpu_addr: u64,
    pitch: usize,
    rect_w: usize,
    rect_h: usize,
    geometry: VfPrimitiveGeometry,
) -> Option<TriangleDrawPrep> {
    let target_w = u32::try_from(rect_w).ok()?;
    let target_h = u32::try_from(rect_h).ok()?;
    let rt_pitch = u32::try_from(pitch).ok()?;
    if warm.draw_state_len == 0 {
        return None;
    }

    let vertex_proof = write_triangle_vertex_slice(warm, geometry.label(), &geometry.vertices())?;

    unsafe {
        core::ptr::write_bytes(warm.draw_state_virt, 0, warm.draw_state_len);
    }
    crate::intel::dma_flush(warm.draw_state_virt, warm.draw_state_len);

    Some(TriangleDrawPrep {
        vue_capture: false,
        fixed_gl: None,

        voxy_headless: false,
        voxy_figure: false,
        microfont_aa: false,
        vertex_count: vertex_proof.vertex_count,
        vertex_stride: vertex_proof.vertex_stride,
        vertex_buffer_bytes: u32::try_from(vertex_proof.byte_len).ok()?,
        vertex_format: TriangleVertexFormat::Float3,
        vertex_gpu_addr: vertex_proof.gpu_addr,
        index_buffer: None,
        indirect_args_gpu_addr: None,
        native: None,
        sampled_texture: None,
        metallic_roughness_texture: None,
        pbr_material: None,
        emissive_factor: [0.0; 3],
        state_gpu_addr: GPU_VA_DRAW_STATE_BASE,
        rt_gpu_addr: dst_gpu_addr,
        rt_surface_format: SURFACE_FORMAT_R8G8B8A8_UNORM,
        rt_samples: 1,
        rt_pitch,
        target_w,
        target_h,
    })
}

fn prepare_triangle_draw_resources_for_vertex_slice(
    warm: RenderWarmState,
    dst_gpu_addr: u64,
    pitch: usize,
    rect_w: usize,
    rect_h: usize,
    label: &'static str,
    vertices: &[[f32; 3]],
) -> Option<TriangleDrawPrep> {
    prepare_triangle_draw_resources_for_vertex_slice_with_state_clear(
        warm,
        dst_gpu_addr,
        pitch,
        rect_w,
        rect_h,
        label,
        vertices,
        true,
    )
}

/// Scene state is completely overwritten by shader/state staging immediately
/// after resource preparation, so clearing and publishing the whole 8 KiB
/// slot here would only duplicate that later visibility operation.
fn prepare_triangle_draw_resources_for_scene_vertex_slice(
    warm: RenderWarmState,
    dst_gpu_addr: u64,
    pitch: usize,
    rect_w: usize,
    rect_h: usize,
    label: &'static str,
    vertices: &[[f32; 3]],
) -> Option<TriangleDrawPrep> {
    prepare_triangle_draw_resources_for_vertex_slice_with_state_clear(
        warm,
        dst_gpu_addr,
        pitch,
        rect_w,
        rect_h,
        label,
        vertices,
        false,
    )
}

fn prepare_triangle_draw_resources_for_vertex_slice_with_state_clear(
    warm: RenderWarmState,
    dst_gpu_addr: u64,
    pitch: usize,
    rect_w: usize,
    rect_h: usize,
    label: &'static str,
    vertices: &[[f32; 3]],
    clear_state: bool,
) -> Option<TriangleDrawPrep> {
    let target_w = u32::try_from(rect_w).ok()?;
    let target_h = u32::try_from(rect_h).ok()?;
    let rt_pitch = u32::try_from(pitch).ok()?;
    if vertices.is_empty() || vertices.len() % 3 != 0 {
        return None;
    }
    if warm.vertex_len < vertices.len().saturating_mul(TRIANGLE_DRAW_VERTEX_STRIDE) {
        return None;
    }
    if warm.draw_state_len == 0 {
        return None;
    }

    let vertex_proof = write_triangle_vertex_slice(warm, label, vertices)?;

    if clear_state {
        unsafe {
            core::ptr::write_bytes(warm.draw_state_virt, 0, warm.draw_state_len);
        }
        crate::intel::dma_flush(warm.draw_state_virt, warm.draw_state_len);
    }

    Some(TriangleDrawPrep {
        vue_capture: false,
        fixed_gl: None,

        voxy_headless: false,
        voxy_figure: false,
        microfont_aa: false,
        vertex_count: vertex_proof.vertex_count,
        vertex_stride: vertex_proof.vertex_stride,
        vertex_buffer_bytes: u32::try_from(vertex_proof.byte_len).ok()?,
        vertex_format: TriangleVertexFormat::Float3,
        vertex_gpu_addr: vertex_proof.gpu_addr,
        index_buffer: None,
        indirect_args_gpu_addr: None,
        native: None,
        sampled_texture: None,
        metallic_roughness_texture: None,
        pbr_material: None,
        emissive_factor: [0.0; 3],
        state_gpu_addr: GPU_VA_DRAW_STATE_BASE,
        rt_gpu_addr: dst_gpu_addr,
        rt_surface_format: SURFACE_FORMAT_R8G8B8A8_UNORM,
        rt_samples: 1,
        rt_pitch,
        target_w,
        target_h,
    })
}

fn prepare_triangle_draw_resources_for_indexed_vertex_slice(
    warm: RenderWarmState,
    dst_gpu_addr: u64,
    pitch: usize,
    rect_w: usize,
    rect_h: usize,
    label: &'static str,
    vertices: &[[f32; 3]],
    indices: &[u32],
) -> Option<TriangleDrawPrep> {
    let target_w = u32::try_from(rect_w).ok()?;
    let target_h = u32::try_from(rect_h).ok()?;
    let rt_pitch = u32::try_from(pitch).ok()?;
    if vertices.len() < 3
        || indices.is_empty()
        || !indices.len().is_multiple_of(3)
        || indices
            .iter()
            .any(|index| *index as usize >= vertices.len())
    {
        return None;
    }

    let vertex_proof = write_triangle_vertex_slice(warm, label, vertices)?;
    let index_offset = crate::intel::align_up(vertex_proof.byte_len, 64)?;
    let index_byte_len = indices.len().checked_mul(core::mem::size_of::<u32>())?;
    let upload_end = index_offset.checked_add(index_byte_len)?;
    if upload_end > warm.vertex_len {
        return None;
    }

    let index_dst = unsafe { warm.vertex_virt.add(index_offset) as *mut u32 };
    let index_slice = unsafe { core::slice::from_raw_parts_mut(index_dst, indices.len()) };
    index_slice.copy_from_slice(indices);
    let cpu_readback_ok = index_slice == indices;
    crate::intel::dma_flush(unsafe { warm.vertex_virt.add(index_offset) }, index_byte_len);

    let index_gpu_addr = GPU_VA_VERTEX_BASE.checked_add(index_offset as u64)?;
    intel_render_focus_log!(
        "indexed-mesh-upload-proof accepted={} geometry={} unique_vertices={} indices={} triangles={} vertex_bytes={} index_bytes={} total_bytes={} vb_gpu=0x{:X} ib_gpu=0x{:X} index_format=u32 persistent_mapping=1 cpu_readback_ok={} does_not_prove=index_fetch\n",
        cpu_readback_ok as u8,
        label,
        vertices.len(),
        indices.len(),
        indices.len() / 3,
        vertex_proof.byte_len,
        index_byte_len,
        upload_end,
        vertex_proof.gpu_addr,
        index_gpu_addr,
        cpu_readback_ok as u8,
    );
    if !cpu_readback_ok {
        return None;
    }

    unsafe {
        core::ptr::write_bytes(warm.draw_state_virt, 0, warm.draw_state_len);
    }
    crate::intel::dma_flush(warm.draw_state_virt, warm.draw_state_len);

    Some(TriangleDrawPrep {
        vue_capture: false,
        fixed_gl: None,

        voxy_headless: false,
        voxy_figure: false,
        microfont_aa: false,
        vertex_count: u32::try_from(indices.len()).ok()?,
        vertex_stride: vertex_proof.vertex_stride,
        vertex_buffer_bytes: u32::try_from(vertex_proof.byte_len).ok()?,
        vertex_format: TriangleVertexFormat::Float3,
        vertex_gpu_addr: vertex_proof.gpu_addr,
        index_buffer: Some(TriangleIndexBufferPrep {
            index_count: u32::try_from(indices.len()).ok()?,
            byte_len: u32::try_from(index_byte_len).ok()?,
            gpu_addr: index_gpu_addr,
        }),
        indirect_args_gpu_addr: None,
        native: None,
        sampled_texture: None,
        metallic_roughness_texture: None,
        pbr_material: None,
        emissive_factor: [0.0; 3],
        state_gpu_addr: GPU_VA_DRAW_STATE_BASE,
        rt_gpu_addr: dst_gpu_addr,
        rt_surface_format: SURFACE_FORMAT_R8G8B8A8_UNORM,
        rt_samples: 1,
        rt_pitch,
        target_w,
        target_h,
    })
}

pub(crate) fn create_resident_font_mesh(
    vertices: &[[f32; 2]],
    indices: &[u32],
    bounds: (f32, f32, f32, f32),
) -> Result<ResidentFontMesh, &'static str> {
    if vertices.len() < 3
        || indices.is_empty()
        || !indices.len().is_multiple_of(3)
        || indices
            .iter()
            .any(|index| *index as usize >= vertices.len())
    {
        return Err("resident-font-shape");
    }
    if crate::intel::claimed_device().is_none() {
        return Err("no-device");
    }
    let warm = warm_state().ok_or("render-boot-not-ready")?;
    if render_ppgtt_pml4_phys() == 0 || warm.vertex_len == 0 {
        return Err("render-ppgtt");
    }

    let (min_x, min_y, max_x, max_y) = bounds;
    let width = (max_x - min_x).max(1.0);
    let height = (max_y - min_y).max(1.0);
    let scale = 1.8 / width.max(height);
    let center_x = (min_x + max_x) * 0.5;
    let center_y = (min_y + max_y) * 0.5;
    let mut draw_vertices = Vec::with_capacity(vertices.len());
    for source in vertices {
        draw_vertices.push([
            (source[0] - center_x) * scale,
            (center_y - source[1]) * scale,
            0.5,
        ]);
    }
    let mut draw_indices = Vec::with_capacity(indices.len());
    for triangle in indices.chunks_exact(3) {
        let v0 = draw_vertices[triangle[0] as usize];
        let v1 = draw_vertices[triangle[1] as usize];
        let v2 = draw_vertices[triangle[2] as usize];
        let area2 = (v1[0] - v0[0]) * (v2[1] - v0[1]) - (v1[1] - v0[1]) * (v2[0] - v0[0]);
        if area2 < 0.0 {
            draw_indices.extend_from_slice(&[triangle[0], triangle[2], triangle[1]]);
        } else {
            draw_indices.extend_from_slice(triangle);
        }
    }

    create_resident_triangle_mesh(&draw_vertices, &draw_indices)
}

/// Upload an indexed clip-space triangle mesh into persistent render PPGTT
/// storage. Draw calls borrow its GPU addresses directly until release.
pub(crate) fn create_resident_triangle_mesh(
    draw_vertices: &[[f32; 3]],
    draw_indices: &[u32],
) -> Result<ResidentTriangleMesh, &'static str> {
    create_resident_indexed_mesh(
        draw_vertices,
        draw_indices,
        ResidentScenePrimitiveTopology::TriangleList,
    )
}

pub(crate) fn create_resident_indexed_mesh(
    draw_vertices: &[[f32; 3]],
    draw_indices: &[u32],
    topology: ResidentScenePrimitiveTopology,
) -> Result<ResidentTriangleMesh, &'static str> {
    let topology_valid = topology.accepts_index_count(draw_indices.len());
    if !topology_valid
        || draw_vertices
            .iter()
            .flatten()
            .any(|component| !component.is_finite())
        || draw_indices
            .iter()
            .any(|index| *index as usize >= draw_vertices.len())
    {
        return Err("resident-indexed-shape");
    }
    create_resident_triangle_mesh_typed(
        draw_vertices,
        draw_indices,
        TriangleVertexFormat::Float3,
        None,
    )
}

/// Upload the authenticated WGPU position+UV vertex contract without
/// discarding the second attribute at the broker boundary.
pub(crate) fn create_resident_textured_triangle_mesh(
    draw_vertices: &[[f32; 5]],
    draw_indices: &[u32],
) -> Result<ResidentTriangleMesh, &'static str> {
    create_resident_textured_indexed_mesh(
        draw_vertices,
        draw_indices,
        ResidentScenePrimitiveTopology::TriangleList,
    )
}

fn validate_resident_textured_mesh_shape(
    draw_vertices: &[[f32; 5]],
    draw_indices: &[u32],
    topology: ResidentScenePrimitiveTopology,
) -> Result<(), &'static str> {
    if !topology.accepts_index_count(draw_indices.len())
        || draw_vertices
            .iter()
            .flatten()
            .any(|component| !component.is_finite())
        || draw_indices
            .iter()
            .any(|index| *index as usize >= draw_vertices.len())
    {
        return Err("resident-textured-indexed-shape");
    }
    Ok(())
}

/// Upload position+UV vertices and the client's native primitive index plan.
/// Shader attribute layout and primitive assembly are independent: QUADLIST
/// uses the same sampled shader as triangles with four indices per polygon.
pub(crate) fn create_resident_textured_indexed_mesh(
    draw_vertices: &[[f32; 5]],
    draw_indices: &[u32],
    topology: ResidentScenePrimitiveTopology,
) -> Result<ResidentTriangleMesh, &'static str> {
    validate_resident_textured_mesh_shape(draw_vertices, draw_indices, topology)?;
    create_resident_triangle_mesh_typed(
        draw_vertices,
        draw_indices,
        TriangleVertexFormat::PosUv,
        None,
    )
}

/// Charge the page-rounded backing, including the indirect draw record.
pub(crate) fn resident_streaming_textured_indexed_mesh_storage_bytes(
    vertex_capacity: usize,
    index_capacity: usize,
) -> Option<usize> {
    resident_triangle_mesh_layout::<[f32; 5]>(vertex_capacity, index_capacity)
        .map(|(_, _, bytes)| bytes)
}

pub(crate) fn create_resident_streaming_textured_indexed_mesh(
    vertices: &[[f32; 5]],
    indices: &[u32],
    topology: ResidentScenePrimitiveTopology,
    vertex_capacity: usize,
    index_capacity: usize,
) -> Result<ResidentTriangleMesh, &'static str> {
    validate_resident_textured_mesh_shape(vertices, indices, topology)?;
    create_resident_triangle_mesh_typed_with_capacity(
        vertices,
        indices,
        TriangleVertexFormat::PosUv,
        None,
        vertex_capacity,
        index_capacity,
    )
}

pub(crate) fn resident_streaming_textured_indexed_mesh_fits(
    mesh: &ResidentTriangleMesh,
    vertex_count: usize,
    index_count: usize,
) -> bool {
    resident_textured_mesh_payload_layout(mesh, vertex_count, index_count).is_some()
}

fn resident_textured_mesh_payload_layout(
    mesh: &ResidentTriangleMesh,
    vertex_count: usize,
    index_count: usize,
) -> Option<(usize, usize, usize)> {
    let index_offset = usize::try_from(mesh.index_gpu_addr.checked_sub(mesh.gpu_base)?).ok()?;
    let vertex_bytes = resident_mesh_payload_bytes::<[f32; 5]>(vertex_count)?;
    let index_bytes = resident_mesh_payload_bytes::<u32>(index_count)?;
    (mesh.vertex_format == TriangleVertexFormat::PosUv
        && mesh.vertex_stride as usize == core::mem::size_of::<[f32; 5]>()
        && mesh.carrier.is_none()
        && !mesh.storage_virt.is_null()
        && mesh.storage_virt.cast::<u32>().is_aligned()
        && mesh.vertex_gpu_addr == mesh.gpu_base
        && index_offset.is_multiple_of(64)
        && vertex_bytes <= index_offset
        && index_offset.checked_add(index_bytes)? <= mesh.indirect_args_offset
        && mesh.indirect_args_offset.is_multiple_of(64)
        && mesh.indirect_args_offset.checked_add(DRAW_INDEXED_INDIRECT_BYTES)? <= mesh.storage_bytes
        && mesh.gpu_base.checked_add(mesh.indirect_args_offset as u64)? == mesh.indirect_args_gpu_addr)
        .then_some((index_offset, vertex_bytes, index_bytes))
}

fn resident_mesh_payload_bytes<T>(count: usize) -> Option<usize> {
    let bytes = count.checked_mul(core::mem::size_of::<T>())?;
    (bytes <= u32::MAX as usize).then_some(bytes)
}

#[derive(Default)]
pub(crate) struct IndexedStreamMeshUpdateTiming {
    pub(crate) validate_us: u64,
    pub(crate) copy_us: u64,
    pub(crate) flush_us: u64,
    pub(crate) copied_bytes: usize,
    /// Cache-line-rounded footprint of the flushed payload ranges.
    pub(crate) flushed_bytes: usize,
    pub(crate) used_flushopt: bool,
}

pub(crate) fn indexed_stream_mesh_flushopt_supported() -> bool {
    use core::arch::x86_64::{__cpuid, __cpuid_count};

    const CPUID_7_0_EBX_CLFLUSHOPT: u32 = 1 << 23;
    __cpuid(0).eax >= 7 && __cpuid_count(7, 0).ebx & CPUID_7_0_EBX_CLFLUSHOPT != 0
}

#[inline]
fn indexed_stream_mesh_tsc() -> u64 {
    use core::arch::x86_64::{_mm_lfence, _rdtsc};

    unsafe {
        _mm_lfence();
        let ticks = _rdtsc();
        _mm_lfence();
        ticks
    }
}

fn flush_indexed_stream_mesh_range(ptr: *mut u8, bytes: usize, use_flushopt: bool) -> usize {
    if bytes == 0 {
        return 0;
    }
    const CACHE_LINE_BYTES: usize = 64;
    let first = (ptr as usize) & !(CACHE_LINE_BYTES - 1);
    let end = ptr as usize + bytes;
    if use_flushopt {
        for line in (first..end).step_by(CACHE_LINE_BYTES) {
            unsafe {
                core::arch::asm!(
                    "clflushopt [{line}]",
                    line = in(reg) line,
                    options(nostack, preserves_flags),
                );
            }
        }
        // Drain the writes before the draw can expose the updated payload to
        // the GPU. Keep the fence identical to the legacy DMA flush.
        unsafe { core::arch::x86_64::_mm_mfence() };
    } else {
        crate::intel::dma_flush(ptr, bytes);
    }
    (end - first).div_ceil(CACHE_LINE_BYTES) * CACHE_LINE_BYTES
}

/// Update mapped geometry after the caller has proved exact retirement of
/// every previous draw using this allocation. The caller owns the mesh
/// through the next submission and retains it if retirement is uncertain.
pub(crate) fn update_resident_streaming_textured_indexed_mesh(
    mesh: &mut ResidentTriangleMesh,
    vertices: &[[f32; 5]],
    indices: &[u32],
    topology: ResidentScenePrimitiveTopology,
    use_flushopt: bool,
) -> Result<IndexedStreamMeshUpdateTiming, &'static str> {
    let hz = crate::time::tsc_hz();
    let elapsed_us = |start: u64, end: u64| {
        (u128::from(end.saturating_sub(start)) * 1_000_000 / u128::from(hz)) as u64
    };
    // Check on the executing CPU so a mode request never authorizes an
    // unsupported instruction on another VM carrier.
    let use_flushopt = use_flushopt && indexed_stream_mesh_flushopt_supported();
    let validate_started = indexed_stream_mesh_tsc();
    validate_resident_textured_mesh_shape(vertices, indices, topology)?;
    let (index_offset, vertex_bytes, index_bytes) =
        resident_textured_mesh_payload_layout(mesh, vertices.len(), indices.len())
            .ok_or("resident-textured-stream-capacity")?;
    let index_count = indices.len() as u32;

    let copy_started = indexed_stream_mesh_tsc();
    let index_target = unsafe { mesh.storage_virt.add(index_offset).cast::<u32>() };
    let indirect_target = unsafe { mesh.storage_virt.add(mesh.indirect_args_offset) };
    let mut copied_index_bytes = 0;
    let mut copied_indirect_bytes = 0;
    unsafe {
        core::ptr::copy_nonoverlapping(
            vertices.as_ptr().cast::<u8>(),
            mesh.storage_virt,
            vertex_bytes,
        );
        // Drawing never writes the IB. Keep it untouched while the winding and
        // index plan match the previous payload.
        if core::slice::from_raw_parts(index_target, indices.len()) != indices {
            core::ptr::copy_nonoverlapping(indices.as_ptr(), index_target, indices.len());
            copied_index_bytes = index_bytes;
        }
        if mesh.index_count != index_count {
            copied_indirect_bytes = core::mem::size_of::<u32>();
            core::ptr::copy_nonoverlapping(
                index_count.to_le_bytes().as_ptr(),
                indirect_target,
                copied_indirect_bytes,
            );
        }
    }
    let flush_started = indexed_stream_mesh_tsc();
    let flushed_bytes = flush_indexed_stream_mesh_range(mesh.storage_virt, vertex_bytes, use_flushopt)
        + flush_indexed_stream_mesh_range(index_target.cast(), copied_index_bytes, use_flushopt)
        + flush_indexed_stream_mesh_range(indirect_target, copied_indirect_bytes, use_flushopt);
    let flush_finished = indexed_stream_mesh_tsc();
    mesh.vertex_count = vertices.len() as u32;
    mesh.vertex_bytes = vertex_bytes as u32;
    mesh.index_count = index_count;
    mesh.index_bytes = index_bytes as u32;
    Ok(IndexedStreamMeshUpdateTiming {
        validate_us: elapsed_us(validate_started, copy_started),
        copy_us: elapsed_us(copy_started, flush_started),
        flush_us: elapsed_us(flush_started, flush_finished),
        copied_bytes: vertex_bytes + copied_index_bytes + copied_indirect_bytes,
        flushed_bytes,
        used_flushopt: use_flushopt,
    })
}

#[cfg(test)]
mod resident_textured_mesh_shape_tests {
    use super::{
        ResidentScenePrimitiveTopology as Topology, ResidentTriangleMesh, TriangleVertexFormat,
        indexed_stream_mesh_flushopt_supported, resident_streaming_textured_indexed_mesh_fits,
        resident_triangle_mesh_layout, update_resident_streaming_textured_indexed_mesh,
        validate_resident_textured_mesh_shape,
    };

    const VERTICES: [[f32; 5]; 4] = [
        [-0.9, -0.9, 0.0, 0.0, 1.0],
        [0.9, -0.9, 0.0, 1.0, 1.0],
        [0.9, 0.9, 0.0, 1.0, 0.0],
        [-0.9, 0.9, 0.0, 0.0, 0.0],
    ];

    #[test]
    fn four_index_quad_and_six_index_triangles_share_uv_vertices() {
        assert!(
            validate_resident_textured_mesh_shape(&VERTICES, &[0, 1, 2, 3], Topology::QuadList)
                .is_ok()
        );
        assert!(
            validate_resident_textured_mesh_shape(
                &VERTICES,
                &[0, 1, 2, 3, 0, 2],
                Topology::TriangleList
            )
            .is_ok()
        );
        assert!(
            validate_resident_textured_mesh_shape(&VERTICES, &[0, 1, 2, 3], Topology::TriangleList)
                .is_err()
        );
        assert!(
            validate_resident_textured_mesh_shape(
                &VERTICES,
                &[0, 1, 2, 3, 0, 2],
                Topology::QuadList
            )
            .is_err()
        );
    }

    #[test]
    fn textured_quad_rejects_invalid_attributes_and_out_of_bounds_indices() {
        for component in 0..5 {
            let mut vertices = VERTICES;
            vertices[3][component] = f32::NAN;
            assert!(
                validate_resident_textured_mesh_shape(&vertices, &[0, 1, 2, 3], Topology::QuadList)
                    .is_err()
            );
        }
        assert!(
            validate_resident_textured_mesh_shape(&VERTICES, &[0, 1, 2, 4], Topology::QuadList)
                .is_err()
        );
        assert!(
            validate_resident_textured_mesh_shape(&[], &[0, 1, 2, 3], Topology::QuadList).is_err()
        );
        assert!(validate_resident_textured_mesh_shape(&VERTICES, &[], Topology::QuadList).is_err());
    }

    #[test]
    fn streaming_mesh_updates_active_bounds_and_indirect_count_without_moving_storage() {
        let (index_offset, indirect_offset, bytes) =
            resident_triangle_mesh_layout::<[f32; 5]>(8, 24).unwrap();
        let mut storage = vec![0u32; bytes / 4];
        storage[indirect_offset / 4 + 1] = 1;
        let gpu_base = 0x2000_0000;
        let mut mesh = ResidentTriangleMesh {
            storage_phys: 0,
            storage_virt: storage.as_mut_ptr().cast(),
            storage_bytes: bytes,
            gpu_base,
            vertex_gpu_addr: gpu_base,
            vertex_count: 0,
            vertex_bytes: 0,
            vertex_stride: 20,
            vertex_format: TriangleVertexFormat::PosUv,
            index_gpu_addr: gpu_base + index_offset as u64,
            index_count: 0,
            index_bytes: 0,
            indirect_args_gpu_addr: gpu_base + indirect_offset as u64,
            indirect_args_offset: indirect_offset,
            carrier: None,
        };
        let expanded = [0, 1, 2, 0, 2, 3];
        let changed = [0, 1, 2, 0, 3, 2];
        for (vertices, indices, use_flushopt, copied_bytes) in [
            (&VERTICES[..], &expanded[..], false, 108),
            (&VERTICES[..3], &expanded[..3], true, 64),
            (&VERTICES[..], &expanded[..], false, 84),
            (&VERTICES[..], &changed[..], true, 104),
            (&VERTICES[..], &changed[..], false, 80),
        ] {
            assert!(resident_streaming_textured_indexed_mesh_fits(
                &mesh,
                vertices.len(),
                indices.len(),
            ));
            let timing = update_resident_streaming_textured_indexed_mesh(
                &mut mesh,
                vertices,
                indices,
                Topology::TriangleList,
                use_flushopt,
            )
            .unwrap();
            assert_eq!(timing.copied_bytes, copied_bytes);
            assert!(timing.flushed_bytes >= copied_bytes);
            assert!(timing.flushed_bytes.is_multiple_of(64));
            assert_eq!(
                timing.used_flushopt,
                use_flushopt && indexed_stream_mesh_flushopt_supported(),
            );
            assert_eq!(mesh.vertex_count as usize, vertices.len());
            assert_eq!(mesh.vertex_bytes as usize, core::mem::size_of_val(vertices));
            assert_eq!(mesh.index_count as usize, indices.len());
            assert_eq!(mesh.index_bytes as usize, core::mem::size_of_val(indices));
            assert_eq!(mesh.index_gpu_addr, gpu_base + index_offset as u64);
            assert_eq!(mesh.indirect_args_gpu_addr, gpu_base + indirect_offset as u64);
            assert_eq!(&storage[index_offset / 4..][..indices.len()], indices);
            assert_eq!(
                &storage[indirect_offset / 4..][..5],
                &[indices.len() as u32, 1, 0, 0, 0],
            );
        }

        assert!(!resident_streaming_textured_indexed_mesh_fits(&mesh, 32, 6));
        let previous = storage.clone();
        assert!(update_resident_streaming_textured_indexed_mesh(
            &mut mesh,
            &VERTICES[..3],
            &expanded,
            Topology::TriangleList,
            false,
        )
        .is_err());
        assert_eq!(storage, previous);
        assert_eq!((mesh.vertex_count, mesh.index_count), (4, 6));
    }
}

pub(crate) fn create_picasso_resident_indexed_mesh(
    carrier: PicassoCarrierLease,
    draw_vertices: &[[f32; 3]],
    draw_indices: &[u32],
    topology: ResidentScenePrimitiveTopology,
) -> Result<ResidentTriangleMesh, &'static str> {
    let topology_valid = topology.accepts_index_count(draw_indices.len());
    if !topology_valid
        || draw_vertices
            .iter()
            .flatten()
            .any(|component| !component.is_finite())
        || draw_indices
            .iter()
            .any(|index| *index as usize >= draw_vertices.len())
    {
        return Err("picasso-resident-indexed-shape");
    }
    create_resident_triangle_mesh_typed(
        draw_vertices,
        draw_indices,
        TriangleVertexFormat::Float3,
        Some(carrier),
    )
}

fn create_resident_triangle_mesh_typed<T: Copy>(
    draw_vertices: &[T],
    draw_indices: &[u32],
    vertex_format: TriangleVertexFormat,
    carrier: Option<PicassoCarrierLease>,
) -> Result<ResidentTriangleMesh, &'static str> {
    create_resident_triangle_mesh_typed_with_capacity(
        draw_vertices,
        draw_indices,
        vertex_format,
        carrier,
        draw_vertices.len(),
        draw_indices.len(),
    )
}

fn resident_triangle_mesh_layout<T>(
    vertex_capacity: usize,
    index_capacity: usize,
) -> Option<(usize, usize, usize)> {
    let vertex_bytes = resident_mesh_payload_bytes::<T>(vertex_capacity)?;
    let index_offset = crate::intel::align_up(vertex_bytes, 64)?;
    let index_bytes = resident_mesh_payload_bytes::<u32>(index_capacity)?;
    let index_end = index_offset.checked_add(index_bytes)?;
    // Keep Helio's standard 20-byte indexed-indirect record in the same
    // stable PPGTT allocation as the geometry it addresses.
    let indirect_args_offset = crate::intel::align_up(index_end, 64)?;
    let used_bytes = indirect_args_offset.checked_add(DRAW_INDEXED_INDIRECT_BYTES)?;
    let storage_bytes = crate::intel::align_up(used_bytes, 4096)?;
    Some((index_offset, indirect_args_offset, storage_bytes))
}

fn create_resident_triangle_mesh_typed_with_capacity<T: Copy>(
    draw_vertices: &[T],
    draw_indices: &[u32],
    vertex_format: TriangleVertexFormat,
    carrier: Option<PicassoCarrierLease>,
    vertex_capacity: usize,
    index_capacity: usize,
) -> Result<ResidentTriangleMesh, &'static str> {
    if draw_vertices.len() > vertex_capacity || draw_indices.len() > index_capacity {
        return Err("resident-triangle-capacity");
    }
    if crate::intel::claimed_device().is_none() {
        return Err("no-device");
    }
    if carrier.is_none() {
        let warm = warm_state().ok_or("render-boot-not-ready")?;
        if render_ppgtt_pml4_phys() == 0 || warm.vertex_len == 0 {
            return Err("render-ppgtt");
        }
    }

    let (index_offset, indirect_args_offset, storage_bytes) =
        resident_triangle_mesh_layout::<T>(vertex_capacity, index_capacity)
            .ok_or("resident-triangle-bytes")?;
    let vertex_bytes = core::mem::size_of_val(draw_vertices);
    let index_bytes = core::mem::size_of_val(draw_indices);
    let vertex_count = u32::try_from(draw_vertices.len()).map_err(|_| "resident-triangle-count")?;
    let vertex_bytes_u32 = u32::try_from(vertex_bytes).map_err(|_| "resident-triangle-count")?;
    let index_count = u32::try_from(draw_indices.len()).map_err(|_| "resident-triangle-count")?;
    let index_bytes_u32 = u32::try_from(index_bytes).map_err(|_| "resident-triangle-count")?;
    let vertex_stride = u32::try_from(core::mem::size_of::<T>()).map_err(|_| "resident-triangle-count")?;
    let gpu_base = match carrier {
        Some(carrier) => reserve_picasso_render1_resource_va(carrier, storage_bytes)
            .ok_or("picasso-resident-triangle-va")?,
        None => reserve_persistent_render_gpu_va(storage_bytes).ok_or("resident-triangle-va")?,
    };
    let index_gpu_addr = gpu_base
        .checked_add(index_offset as u64)
        .ok_or("resident-triangle-address")?;
    let indirect_args_gpu_addr = gpu_base
        .checked_add(indirect_args_offset as u64)
        .ok_or("resident-triangle-address")?;
    // Resident resources are addressed through PPGTT (52-bit physical PTEs).
    // Keep them out of the constrained below-4-GiB DMA aperture.
    let Some((storage_phys, storage_virt)) = crate::dma::alloc_ppgtt(storage_bytes, 4096) else {
        if carrier.is_none() {
            recycle_persistent_render_gpu_va(gpu_base, storage_bytes);
        }
        return Err("resident-triangle-alloc");
    };

    unsafe {
        core::ptr::write_bytes(storage_virt, 0, storage_bytes);
        core::ptr::copy_nonoverlapping(
            draw_vertices.as_ptr() as *const u8,
            storage_virt,
            vertex_bytes,
        );
        core::ptr::copy_nonoverlapping(
            draw_indices.as_ptr() as *const u8,
            storage_virt.add(index_offset),
            index_bytes,
        );
        for (index, value) in [index_count, 1, 0, 0, 0].into_iter().enumerate() {
            core::ptr::copy_nonoverlapping(
                value.to_le_bytes().as_ptr(),
                storage_virt.add(indirect_args_offset + index * core::mem::size_of::<u32>()),
                core::mem::size_of::<u32>(),
            );
        }
    }
    crate::intel::dma_flush(storage_virt, storage_bytes);
    let mapped = match carrier {
        Some(carrier) => crate::gpu::physical::physical_device().is_some_and(|physical| {
            map_picasso_render1_resource_range(
                carrier,
                physical,
                gpu_base,
                storage_phys,
                storage_bytes,
            )
        }),
        None => map_render_ppgtt_range(gpu_base, storage_phys, storage_bytes),
    };
    if !mapped {
        crate::dma::dealloc(storage_virt, storage_bytes);
        if carrier.is_none() {
            recycle_persistent_render_gpu_va(gpu_base, storage_bytes);
        }
        return Err("resident-triangle-map");
    }

    let resident = ResidentTriangleMesh {
        storage_phys,
        storage_virt,
        storage_bytes,
        gpu_base,
        vertex_gpu_addr: gpu_base,
        vertex_count,
        vertex_bytes: vertex_bytes_u32,
        vertex_stride,
        vertex_format,
        index_gpu_addr,
        index_count,
        index_bytes: index_bytes_u32,
        indirect_args_gpu_addr,
        indirect_args_offset,
        carrier,
    };
    intel_render_focus_log!(
        "resident-triangle upload authority=gpu-resident phys=0x{:X} gpu=0x{:X} bytes=0x{:X} vertices={} indices={} indirect_gpu=0x{:X} indirect_stride={} cpu_uploads=1 retained=1\n",
        resident.storage_phys,
        resident.gpu_base,
        resident.storage_bytes,
        resident.vertex_count,
        resident.index_count,
        resident.indirect_args_gpu_addr,
        DRAW_INDEXED_INDIRECT_BYTES,
    );
    Ok(resident)
}

pub(crate) fn release_resident_font_mesh(mesh: &ResidentFontMesh) -> bool {
    release_resident_triangle_mesh(mesh)
}

/// Replace a resident job's vertex/index payload without changing its PPGTT
/// mapping. Stable projected topology makes camera and transform updates cheap
/// while color changes require no geometry write at all.
pub(crate) fn update_resident_triangle_mesh(
    mesh: &ResidentTriangleMesh,
    vertices: &[[f32; 3]],
    indices: &[u32],
) -> Result<(), &'static str> {
    let vertex_bytes = vertices
        .len()
        .checked_mul(core::mem::size_of::<[f32; 3]>())
        .ok_or("resident-triangle-bytes")?;
    let index_bytes = indices
        .len()
        .checked_mul(core::mem::size_of::<u32>())
        .ok_or("resident-triangle-bytes")?;
    if vertices.len() != mesh.vertex_count as usize
        || indices.len() != mesh.index_count as usize
        || vertex_bytes != mesh.vertex_bytes as usize
        || index_bytes != mesh.index_bytes as usize
        || vertices
            .iter()
            .flatten()
            .any(|component| !component.is_finite())
        || indices
            .iter()
            .any(|index| *index as usize >= vertices.len())
    {
        return Err("resident-triangle-update-shape");
    }
    let index_offset = usize::try_from(mesh.index_gpu_addr.saturating_sub(mesh.gpu_base))
        .map_err(|_| "resident-triangle-address")?;
    if index_offset.saturating_add(index_bytes) > mesh.storage_bytes {
        return Err("resident-triangle-address");
    }
    unsafe {
        core::ptr::copy_nonoverlapping(
            vertices.as_ptr() as *const u8,
            mesh.storage_virt,
            vertex_bytes,
        );
        core::ptr::copy_nonoverlapping(
            indices.as_ptr() as *const u8,
            mesh.storage_virt.add(index_offset),
            index_bytes,
        );
    }
    // Only the live vertex/index payload changed. Flushing the page-rounded
    // allocation made small streaming meshes pay for untouched tail space on
    // every frame.
    crate::intel::dma_flush(mesh.storage_virt, index_offset + index_bytes);
    Ok(())
}

/// Replace only the mutable vertex payload of a resident indexed mesh.
///
/// Helio keeps mesh topology resident while cameras and object transforms
/// change. Its indexed scene paths therefore must not copy or flush the
/// immutable index range again on every frame.
pub(crate) fn update_resident_triangle_vertices(
    mesh: &ResidentTriangleMesh,
    vertices: &[[f32; 3]],
) -> Result<(), &'static str> {
    let vertex_bytes = vertices
        .len()
        .checked_mul(core::mem::size_of::<[f32; 3]>())
        .ok_or("resident-triangle-bytes")?;
    if vertices.len() != mesh.vertex_count as usize
        || vertex_bytes != mesh.vertex_bytes as usize
        || vertices
            .iter()
            .flatten()
            .any(|component| !component.is_finite())
        || vertex_bytes > mesh.storage_bytes
    {
        return Err("resident-triangle-update-shape");
    }
    unsafe {
        core::ptr::copy_nonoverlapping(
            vertices.as_ptr() as *const u8,
            mesh.storage_virt,
            vertex_bytes,
        );
    }
    crate::intel::dma_flush(mesh.storage_virt, vertex_bytes);
    Ok(())
}

/// Replace only position/UV data while retaining a textured mesh's index plan.
/// The caller must first prove retirement of the preceding draw, just as for
/// `update_resident_triangle_vertices`.
pub(crate) fn update_resident_textured_vertices(
    mesh: &ResidentTriangleMesh,
    vertices: &[[f32; 5]],
) -> Result<(), &'static str> {
    let vertex_bytes = vertices
        .len()
        .checked_mul(core::mem::size_of::<[f32; 5]>())
        .ok_or("resident-textured-update-bytes")?;
    if mesh.vertex_format != TriangleVertexFormat::PosUv
        || vertices.len() != mesh.vertex_count as usize
        || vertex_bytes != mesh.vertex_bytes as usize
        || vertex_bytes > mesh.storage_bytes
        || vertices.iter().flatten().any(|value| !value.is_finite())
    {
        return Err("resident-textured-update-shape");
    }
    unsafe {
        core::ptr::copy_nonoverlapping(vertices.as_ptr().cast::<u8>(), mesh.storage_virt, vertex_bytes);
    }
    crate::intel::dma_flush(mesh.storage_virt, vertex_bytes);
    Ok(())
}


pub(crate) fn release_resident_triangle_mesh(mesh: &ResidentTriangleMesh) -> bool {
    if let Some(carrier) = mesh.carrier {
        let Some(physical) = crate::gpu::physical::physical_device() else {
            return false;
        };
        if !unmap_picasso_render1_range(carrier, physical, mesh.gpu_base, mesh.storage_bytes) {
            return false;
        }
        crate::dma::dealloc(mesh.storage_virt, mesh.storage_bytes);
        return true;
    }
    if !unmap_render_ppgtt_range(mesh.gpu_base, mesh.storage_bytes) {
        return false;
    }
    crate::dma::dealloc(mesh.storage_virt, mesh.storage_bytes);
    recycle_persistent_render_gpu_va(mesh.gpu_base, mesh.storage_bytes);
    true
}

const CHURN_FORWARD_MESH_COUNT: usize = trueos_helio::churn::SHAPE_COUNT;
const CHURN_FORWARD_DRAW_COUNT: usize = trueos_helio::churn::DRAW_GROUP_COUNT;
/// The native-matrix shader is not cube-specific. Picasso uses this same
/// authenticated Helio graphics package with its own immutable PosNormal mesh.
fn picasso_retained_forward_artifact() -> Result<&'static [u8], &'static str> {
    crate::gpu::app_shaders::bytes(8, 0).ok_or("picasso-app-shaders-missing")
}
const CHURN_FORWARD_VERTICES_PER_MESH: usize = 24;
const CHURN_FORWARD_INDICES_PER_MESH: usize = 36;
static CHURN_FORWARD_PIPELINE: spin::Mutex<Option<crate::intel::shader::TrianglePipeline>> =
    spin::Mutex::new(None);
static PICASSO_RETAINED_TEXTURED_PIPELINE: spin::Mutex<
    Option<crate::intel::shader::TrianglePipeline>,
> = spin::Mutex::new(None);
fn picasso_retained_textured_vs() -> Result<&'static [u32], &'static str> {
    crate::gpu::app_shaders::words(10, 0).ok_or("picasso-app-shaders-missing")
}
const PICASSO_RETAINED_TEXTURED_PS: &[u32] =
    crate::intel::shader::SAMPLED_TEXTURE_PS_SIMD16_CODE;


fn bootstrap_churn_meshes()
-> [trueos_helio::churn::MeshDescriptor; CHURN_FORWARD_MESH_COUNT] {
    core::array::from_fn(|mesh_id| trueos_helio::churn::MeshDescriptor {
        mesh_id: mesh_id as u32,
        half_extents: [1.0; 3],
        first_vertex: (mesh_id * CHURN_FORWARD_VERTICES_PER_MESH) as u32,
        vertex_count: CHURN_FORWARD_VERTICES_PER_MESH as u32,
        first_index: (mesh_id * CHURN_FORWARD_INDICES_PER_MESH) as u32,
        index_count: CHURN_FORWARD_INDICES_PER_MESH as u32,
        base_vertex: (mesh_id * CHURN_FORWARD_VERTICES_PER_MESH) as i32,
    })
}

fn churn_forward_stage_words(bytes: &[u8]) -> Result<&'static [u32], &'static str> {
    if bytes.is_empty() || !bytes.len().is_multiple_of(core::mem::size_of::<u32>()) {
        return Err("churn-native-stage-shape");
    }
    let mut words = Vec::with_capacity(bytes.len() / 4);
    for chunk in bytes.chunks_exact(4) {
        words.push(u32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]));
    }
    // The embedded artifact and this service are both boot-lifetime owners.
    // Keeping one aligned native-code copy avoids assuming that a packed
    // HELIOA section happens to have Rust `u32` alignment.
    Ok(alloc::boxed::Box::leak(words.into_boxed_slice()))
}

fn churn_forward_pipeline(
    artifact: trueos_helio::Artifact<'_>,
    program: trueos_helio::churn_forward::Program<'_>,
) -> Result<crate::intel::shader::TrianglePipeline, &'static str> {
    use crate::intel::shader::{
        DispatchMode, ShaderKernelMetadata, TrianglePipeline, TrianglePixelShader,
        TrianglePixelShaderMetadata, TriangleVertexShader, TriangleVertexShaderMetadata,
    };

    let vertex = program.vertex_stage();
    let fragment = program.fragment_stage();
    if vertex.simd_width != 8
        || fragment.simd_width != 8
        || vertex.code_offset_bytes != 0
        || fragment.code_offset_bytes != 0
        || vertex.code_alignment_bytes != 64
        || fragment.code_alignment_bytes != 64
        || vertex.ksp_offset_bytes != 0
        || fragment.ksp_offset_bytes != 0
        || vertex.grf_start_register != 2
        || fragment.grf_start_register != 4
        || vertex.grf_used != 128
        || fragment.grf_used != 128
        || vertex.max_threads != 64
        || fragment.max_threads != 64
        || vertex.binding_table_entry_count != 4
        || fragment.binding_table_entry_count != 1
        || vertex.sampler_count != 0
        || fragment.sampler_count != 0
        || vertex.push_constant_bytes != 0
        || fragment.push_constant_bytes != 0
        || vertex.urb_entry_output_length != 1
        || vertex.num_varying_inputs != 0
        || fragment.urb_entry_output_length != 0
        || fragment.num_varying_inputs != 2
        || !fragment.uses_vmask
        || fragment.computed_stencil
        || fragment.persample_dispatch
        || fragment.computed_depth_mode != 0
        || fragment.flat_inputs != 2
    {
        return Err("churn-native-stage-contract");
    }
    let mut cached = CHURN_FORWARD_PIPELINE.lock();
    if let Some(pipeline) = *cached {
        return Ok(pipeline);
    }
    let vs_section = artifact
        .section(vertex.section_name)
        .ok_or("churn-native-vs-section")?;
    let ps_section = artifact
        .section(fragment.section_name)
        .ok_or("churn-native-ps-section")?;
    let vs_code = churn_forward_stage_words(vs_section.data)?;
    let ps_code = churn_forward_stage_words(ps_section.data)?;
    let ps_offset =
        crate::intel::align_up(vs_section.data.len(), 64).ok_or("churn-native-shader-layout")?;
    let ps_offset = u32::try_from(ps_offset).map_err(|_| "churn-native-shader-layout")?;

    let kernel = |stage: trueos_helio::churn_forward::StageRef<'_>, offset| {
        Ok::<_, &'static str>(ShaderKernelMetadata {
            code_offset_bytes: offset,
            code_size_bytes: stage.code_size_bytes,
            code_alignment_bytes: stage.code_alignment_bytes,
            ksp_offset_bytes: stage.ksp_offset_bytes,
            dispatch_mode: DispatchMode::Simd8,
            grf_start_register: u8::try_from(stage.grf_start_register)
                .map_err(|_| "churn-native-stage-metadata")?,
            grf_used: u8::try_from(stage.grf_used).map_err(|_| "churn-native-stage-metadata")?,
            push_constant_bytes: stage.push_constant_bytes,
            binding_table_entry_count: u8::try_from(stage.binding_table_entry_count)
                .map_err(|_| "churn-native-stage-metadata")?,
            sampler_count: u8::try_from(stage.sampler_count)
                .map_err(|_| "churn-native-stage-metadata")?,
        })
    };
    let pipeline = TrianglePipeline {
        vs: TriangleVertexShader {
            meta: TriangleVertexShaderMetadata {
                kernel: kernel(vertex, 0)?,
                max_threads: vertex.max_threads,
                urb_entry_output_length: u8::try_from(vertex.urb_entry_output_length)
                    .map_err(|_| "churn-native-stage-metadata")?,
            },
            code: vs_code,
        },
        ps: TrianglePixelShader {
            meta: TrianglePixelShaderMetadata {
                kernel: kernel(fragment, ps_offset)?,
                num_varying_inputs: u8::try_from(fragment.num_varying_inputs)
                    .map_err(|_| "churn-native-stage-metadata")?,
                uses_vmask: fragment.uses_vmask,
                computed_stencil: fragment.computed_stencil,
                persample_dispatch: fragment.persample_dispatch,
                computed_depth_mode: fragment.computed_depth_mode,
                flat_inputs: fragment.flat_inputs,
            },
            code: ps_code,
        },
    };
    *cached = Some(pipeline);
    Ok(pipeline)
}

fn picasso_retained_textured_pipeline()
-> Result<crate::intel::shader::TrianglePipeline, &'static str> {
    use crate::intel::shader::{
        DispatchMode, ShaderKernelMetadata, TrianglePipeline, TrianglePixelShader,
        TrianglePixelShaderMetadata, TriangleVertexShader, TriangleVertexShaderMetadata,
    };

    let mut cached = PICASSO_RETAINED_TEXTURED_PIPELINE.lock();
    if let Some(pipeline) = *cached {
        return Ok(pipeline);
    }
    if core::mem::size_of_val(picasso_retained_textured_vs()?) != 648 || core::mem::size_of_val(PICASSO_RETAINED_TEXTURED_PS) != 160 {
        return Err("picasso-retained-textured-stage-shape");
    }
    let ps_offset = crate::intel::align_up(core::mem::size_of_val(picasso_retained_textured_vs()?), 64)
        .and_then(|offset| u32::try_from(offset).ok())
        .ok_or("picasso-retained-textured-stage-layout")?;
    let pipeline = TrianglePipeline {
        // This is the authored retained-material ABI: position and UV are
        // fetched independently, transforms remain GPU-resident, and UV is
        // exported as the sole perspective-interpolated PS attribute.
        vs: TriangleVertexShader {
            code: picasso_retained_textured_vs()?,
            meta: TriangleVertexShaderMetadata {
                kernel: ShaderKernelMetadata {
                    code_offset_bytes: 0,
                    code_size_bytes: 648,
                    code_alignment_bytes: 64,
                    ksp_offset_bytes: 0,
                    dispatch_mode: DispatchMode::Simd8,
                    grf_start_register: 2,
                    grf_used: 128,
                    push_constant_bytes: 0,
                    binding_table_entry_count: 4,
                    sampler_count: 0,
                },
                max_threads: 64,
                urb_entry_output_length: 2,
            },
        },
        ps: TrianglePixelShader {
            code: PICASSO_RETAINED_TEXTURED_PS,
            meta: TrianglePixelShaderMetadata {
                kernel: ShaderKernelMetadata {
                    code_offset_bytes: ps_offset,
                    code_size_bytes: 160,
                    code_alignment_bytes: 64,
                    ksp_offset_bytes: 0,
                    dispatch_mode: DispatchMode::Simd16,
                    // Same sampled executable as clip_position3_uv_texture:
                    // SIMD16 barycentrics occupy g2..g5; setup starts at g6.
                    grf_start_register: 6,
                    grf_used: 128,
                    push_constant_bytes: 0,
                    binding_table_entry_count: 3,
                    sampler_count: 1,
                },
                num_varying_inputs: 1,
                uses_vmask: true,
                computed_stencil: false,
                persample_dispatch: false,
                computed_depth_mode: 0,
                flat_inputs: 0,
            },
        },
    };
    *cached = Some(pipeline);
    Ok(pipeline)
}

/// Replay the working authored-UV shader contract over the current PBR mesh.
/// The draw is an encoding-time copy: its 48-byte pitch, geometry, transforms,
/// indices, render target and retained resources are never repacked or edited.
fn prepare_picasso_retained_uv_diagnostic(
    draw: &mut TriangleDrawPrep,
) -> Result<(crate::intel::shader::TrianglePipeline, TriangleFrontEndContract), &'static str> {
    let pipeline = picasso_retained_textured_pipeline()?;
    let front_end = configure_picasso_retained_uv_diagnostic(draw, picasso_cull_enabled())?;

    Ok((pipeline, front_end))
}



fn configure_picasso_retained_uv_diagnostic(
    draw: &mut TriangleDrawPrep,
    cull_enabled: bool,
) -> Result<TriangleFrontEndContract, &'static str> {
    if draw.vertex_format != TriangleVertexFormat::PosNormalUvTangent
        || draw.vertex_stride != 48
        || draw.pbr_material.is_none()
        || draw.sampled_texture.is_none()
    {
        return Err("picasso-uv-diagnostic-requires-pbr-mesh");
    }
    let mut native = draw.native.ok_or("picasso-uv-diagnostic-requires-native")?;
    native.vf_sgvs_dw1 = 0xE002_4002;
    native.vf_sgvs_2_dw1 = 0xB002_0002;
    native.vertex_element_count = 3;
    native.vf_component_packing = [0x0000_0A37, 0, 0, 0];
    // Preserve the current host culling override after removing the PBR tag.
    native.double_sided |= !cull_enabled;
    draw.native = Some(native);
    draw.vertex_format = TriangleVertexFormat::PosNormalUv;
    draw.pbr_material = None;
    draw.metallic_roughness_texture = None;
    Ok(TriangleFrontEndContract {
        label: "picasso-retained-authored-uv-diagnostic-tangent48",
        two_sided: false,
        vs_urb_output_length_override: Some(2),
        vs_urb_read_length: 1,
        sbe_read_offset: 1,
        sbe_read_length: 1,
        force_sbe_read_offset: true,
        force_sbe_read_length: true,
        force_vs_with_vf_synthesized_vue: false,
    })
}

fn build_churn_forward_geometry(
    meshes: &[trueos_helio::churn::MeshDescriptor; CHURN_FORWARD_MESH_COUNT],
) -> Result<(Vec<u8>, Vec<u8>), &'static str> {
    let mut vertices = Vec::with_capacity(
        CHURN_FORWARD_MESH_COUNT
            * CHURN_FORWARD_VERTICES_PER_MESH
            * trueos_helio::churn_forward::VERTEX_STRIDE as usize,
    );
    let mut indices = Vec::with_capacity(
        CHURN_FORWARD_MESH_COUNT * CHURN_FORWARD_INDICES_PER_MESH * core::mem::size_of::<u32>(),
    );
    const FACE_INDICES: [u32; 6] = [0, 1, 2, 0, 2, 3];
    for (mesh_index, mesh) in meshes.iter().enumerate() {
        if mesh.mesh_id != mesh_index as u32
            || mesh.first_vertex != (mesh_index * CHURN_FORWARD_VERTICES_PER_MESH) as u32
            || mesh.vertex_count != CHURN_FORWARD_VERTICES_PER_MESH as u32
            || mesh.first_index != (mesh_index * CHURN_FORWARD_INDICES_PER_MESH) as u32
            || mesh.index_count != CHURN_FORWARD_INDICES_PER_MESH as u32
            || mesh.base_vertex != (mesh_index * CHURN_FORWARD_VERTICES_PER_MESH) as i32
            || mesh
                .half_extents
                .iter()
                .any(|extent| !extent.is_finite() || *extent <= 0.0)
        {
            return Err("churn-native-mesh-contract");
        }
        let [x, y, z] = mesh.half_extents;
        let faces = [
            ([0.0, 0.0, 1.0], [[-x, -y, z], [x, -y, z], [x, y, z], [-x, y, z]]),
            ([0.0, 0.0, -1.0], [[x, -y, -z], [-x, -y, -z], [-x, y, -z], [x, y, -z]]),
            ([1.0, 0.0, 0.0], [[x, -y, z], [x, -y, -z], [x, y, -z], [x, y, z]]),
            ([-1.0, 0.0, 0.0], [[-x, -y, -z], [-x, -y, z], [-x, y, z], [-x, y, -z]]),
            ([0.0, 1.0, 0.0], [[-x, y, z], [x, y, z], [x, y, -z], [-x, y, -z]]),
            ([0.0, -1.0, 0.0], [[-x, -y, -z], [x, -y, -z], [x, -y, z], [-x, -y, z]]),
        ];
        for (face_index, (normal, corners)) in faces.into_iter().enumerate() {
            for position in corners {
                for component in position.into_iter().chain(normal) {
                    vertices.extend_from_slice(&component.to_le_bytes());
                }
            }
            for index in FACE_INDICES {
                let index = (face_index as u32) * 4 + index;
                indices.extend_from_slice(&index.to_le_bytes());
            }
        }
    }
    Ok((vertices, indices))
}

/// Build one immutable indexed cube topology for every compacted output slot.
///
/// The transformer authors 24 unique Float32x3 positions per slot.  Repeating
/// the six-face index pattern lets its 20-byte output records remain exact
/// WGPU `DrawIndexedIndirectArgs`: a group selects a contiguous slot range via
/// `first_index = first_slot * 36` and `index_count = slot_count * 36`.
fn build_churn_expanded_indices(max_instances: usize) -> Result<Vec<u8>, &'static str> {
    const FACE_INDICES: [u32; 6] = [0, 1, 2, 0, 2, 3];
    let index_count = max_instances
        .checked_mul(CHURN_FORWARD_INDICES_PER_MESH)
        .ok_or("churn-expanded-index-capacity")?;
    let mut indices = Vec::with_capacity(
        index_count
            .checked_mul(core::mem::size_of::<u32>())
            .ok_or("churn-expanded-index-capacity")?,
    );
    for slot in 0..max_instances {
        let slot_vertex = slot
            .checked_mul(CHURN_FORWARD_VERTICES_PER_MESH)
            .ok_or("churn-expanded-index-capacity")?;
        let slot_vertex =
            u32::try_from(slot_vertex).map_err(|_| "churn-expanded-index-capacity")?;
        for face in 0..6u32 {
            let face_vertex = slot_vertex
                .checked_add(face * 4)
                .ok_or("churn-expanded-index-capacity")?;
            for index in FACE_INDICES {
                indices.extend_from_slice(
                    &face_vertex
                        .checked_add(index)
                        .ok_or("churn-expanded-index-capacity")?
                        .to_le_bytes(),
                );
            }
        }
    }
    Ok(indices)
}



const _: () = {
    assert!(
        core::mem::size_of::<trueos_helio::retained_transform::RetainedTransformNode>()
            == crate::intel::gpgpu::GPGPU_HELIO_HIERARCHY_NODE_BYTES
    );
    assert!(
        core::mem::size_of::<trueos_helio::retained_transform::Affine3x4>()
            == crate::intel::gpgpu::GPGPU_HELIO_AFFINE_BYTES
    );
};






fn churn_hierarchy_node_capacity(max_instances: usize) -> Option<usize> {
    let max_rows = crate::intel::gpgpu::GPGPU_HELIO_MAX_ROWS as usize;
    let max_nodes = crate::intel::gpgpu::GPGPU_HELIO_MAX_HIERARCHY_NODES as usize;
    if max_instances == 0 || max_instances > max_rows {
        return None;
    }
    max_instances
        .checked_add(1)
        .filter(|node_capacity| *node_capacity <= max_nodes)
}

fn allocate_resident_churn_hierarchy(
    max_instances: usize,
    carrier: Option<PicassoCarrierLease>,
) -> Result<ResidentChurnHierarchy, &'static str> {
    let node_capacity =
        churn_hierarchy_node_capacity(max_instances).ok_or("churn-hierarchy-node-capacity")?;
    let node_bytes = node_capacity
        .checked_mul(crate::intel::gpgpu::GPGPU_HELIO_HIERARCHY_NODE_BYTES)
        .ok_or("churn-hierarchy-buffer-capacity")?;
    let binding_bytes = node_capacity
        .checked_mul(crate::intel::gpgpu::GPGPU_HELIO_HIERARCHY_DYNAMIC_BINDING_BYTES)
        .ok_or("churn-hierarchy-buffer-capacity")?;
    let affine_bytes = node_capacity
        .checked_mul(crate::intel::gpgpu::GPGPU_HELIO_AFFINE_BYTES)
        .ok_or("churn-hierarchy-buffer-capacity")?;
    let dirty_node_bytes = node_capacity
        .checked_mul(crate::intel::gpgpu::GPGPU_HELIO_HIERARCHY_INDEX_BYTES)
        .ok_or("churn-hierarchy-buffer-capacity")?;
    let row_index_bytes = max_instances
        .checked_mul(crate::intel::gpgpu::GPGPU_HELIO_HIERARCHY_INDEX_BYTES)
        .ok_or("churn-hierarchy-buffer-capacity")?;
    let layouts = [
        (node_bytes, "churn-hierarchy-node-allocation"),
        (binding_bytes, "churn-hierarchy-binding-allocation"),
        (affine_bytes, "churn-hierarchy-local-allocation"),
        (affine_bytes, "churn-hierarchy-world-allocation"),
        (dirty_node_bytes, "churn-hierarchy-dirty-local-allocation"),
        (dirty_node_bytes, "churn-hierarchy-dirty-world-allocation"),
        (row_index_bytes, "churn-hierarchy-dirty-row-allocation"),
        (row_index_bytes, "churn-hierarchy-row-leaf-allocation"),
    ];
    let mut allocated = Vec::with_capacity(layouts.len());
    for (bytes, error) in layouts {
        match allocate_resident_render_buffer_for_carrier(carrier, bytes) {
            Ok(buffer) => allocated.push(buffer),
            Err(_) => {
                for buffer in allocated.iter().rev() {
                    let _ = release_resident_render_buffer(buffer);
                }
                return Err(error);
            }
        }
    }
    let buffers: [ResidentRenderBuffer; 8] = match allocated.try_into() {
        Ok(buffers) => buffers,
        Err(buffers) => {
            for buffer in buffers.iter().rev() {
                let _ = release_resident_render_buffer(buffer);
            }
            return Err("churn-hierarchy-allocation-count");
        }
    };
    let [
        nodes,
        dynamic_bindings,
        local_affines,
        world_affines,
        dirty_local_nodes,
        dirty_world_nodes,
        dirty_rows,
        row_leaf_nodes,
    ] = buffers;
    Ok(ResidentChurnHierarchy {
        nodes,
        dynamic_bindings,
        local_affines,
        world_affines,
        dirty_local_nodes,
        dirty_world_nodes,
        dirty_rows,
        row_leaf_nodes,
        node_count: AtomicU32::new(0),
        dirty_local_count: AtomicU32::new(0),
        dirty_world_count: AtomicU32::new(0),
        dirty_row_count: AtomicU32::new(0),
        max_depth: AtomicU32::new(0),
    })
}

fn create_resident_churn_transform(
    max_instances: usize,
    hardware_admission: ChurnHardwareAdmission,
    carrier: Option<PicassoCarrierLease>,
) -> Result<ResidentChurnTransform, &'static str> {
    if max_instances == 0 || max_instances > crate::intel::gpgpu::GPGPU_HELIO_MAX_ROWS as usize {
        return Err("churn-transform-row-capacity");
    }
    let dev = crate::intel::claimed_device().ok_or("no-device")?;
    if !device_admits_churn_retained_transform(hardware_admission, dev.device_id, dev.revision_id) {
        return Err("churn-transform-hardware-unvalidated");
    }
    let artifact = resident_helio_transform_artifact_for_carrier(carrier)?;
    let seed_bytes = max_instances
        .checked_mul(trueos_helio::churn::GpuRetainedTransformSeed::BYTE_LEN)
        .ok_or("churn-transform-buffer-capacity")?;
    let draw_template_bytes = CHURN_FORWARD_DRAW_COUNT
        .checked_mul(trueos_helio::churn::GpuRetainedDrawTemplate::BYTE_LEN)
        .ok_or("churn-transform-buffer-capacity")?;
    let seeds = allocate_resident_render_buffer_for_carrier(carrier, seed_bytes)
        .map_err(|_| "churn-transform-seed-allocation")?;
    let draw_templates =
        match allocate_resident_render_buffer_for_carrier(carrier, draw_template_bytes) {
            Ok(buffer) => buffer,
            Err(_) => {
                let _ = release_resident_render_buffer(&seeds);
                return Err("churn-transform-template-allocation");
            }
        };
    let hierarchy = match allocate_resident_churn_hierarchy(max_instances, carrier) {
        Ok(hierarchy) => hierarchy,
        Err(error) => {
            let _ = release_resident_render_buffer(&draw_templates);
            let _ = release_resident_render_buffer(&seeds);
            return Err(error);
        }
    };
    Ok(ResidentChurnTransform {
        seeds,
        draw_templates,
        hierarchy,
        artifact,
        row_count: AtomicU32::new(0),
    })
}



fn retained_forward_pipeline() -> Result<
    (crate::intel::shader::TrianglePipeline, trueos_helio::churn_forward::Program<'static>),
    &'static str,
> {
    let artifact = trueos_helio::Artifact::parse(picasso_retained_forward_artifact()?)
        .map_err(|_| "churn-native-artifact")?;
    let program = artifact
        .churn_forward_program()
        .map_err(|_| "churn-native-program")?;
    let fetch = program.vertex_fetch();
    let fixed = program.fixed_function();

    let sgvs = program.sgvs();
    let synthetic = program.synthetic_instance_id_element();
    let instancing = program.vf_instancing();
    if fetch.stride != trueos_helio::churn_forward::VERTEX_STRIDE
        || fetch.vf_component_packing_dw0 != 0x0000_0A77
        || fetch.packed_vs_input_count != 8
        || fetch.urb_input_read_length != 1
        || fixed.sbe_read_offset != 1
        || fixed.sbe_read_length != 1
        || fixed.num_sf_attributes != 2
        || synthetic.element_index != 2
        || synthetic.vertex_buffer_index != 31
        || synthetic.surface_format != SURFACE_FORMAT_R32G32_UINT as u16
        || synthetic.component_controls != [VFCOMP_STORE_0 as u8; 4]
        || sgvs.vf_sgvs_dw1 != 0xE002_4002
        || sgvs.vf_sgvs_2_dw1 != 0xB002_0002
        || sgvs.vf_sgvs_2_dw2 != 3
        || instancing.iter().enumerate().any(|(index, state)| {
            state.element_index != index as u16 || state.enabled || state.step_rate != 0
        })
    {
        return Err("churn-native-fixed-function-contract");
    }
    Ok((churn_forward_pipeline(artifact, program)?, program))
}

fn create_resident_churn_forward_with_admission(
    shader: PicassoRetainedShader,
    max_instances: usize,
    meshes: &[trueos_helio::churn::MeshDescriptor; CHURN_FORWARD_MESH_COUNT],
    hardware_admission: ChurnHardwareAdmission,
    carrier: Option<PicassoCarrierLease>,
) -> Result<ResidentChurnForward, &'static str> {
    if max_instances == 0 {
        return Err("churn-native-instance-capacity");
    }
    let Some(dev) = crate::intel::claimed_device() else {
        return Err("no-device");
    };
    // Reject unvalidated devices before allocating or mutating any Render
    // context state. Capability admission must be side-effect free so a
    // compatibility fallback cannot disturb an unrelated live GuC client.
    if !device_admits_churn_forward_native(hardware_admission, dev.device_id, dev.revision_id) {
        return Err("churn-native-device-mismatch");
    }
    // Validate and cache the immutable native code before acquiring any
    // mapped DMA resources. The aligned code copy is a bounded singleton;
    // service retries cannot leak another VS/PS pair.
    use crate::intel::shader::bfly_patches as bfly;
    let geometry = shader.bfly_geometry();
    let ribbon_pixels = geometry
        .and_then(bfly::Geometry::ribbon_texture)
        .map(|kind| {
            crate::gpu::app_shaders::bytes(kind.package_id(), 4)
                .filter(|pixels| pixels.len() == kind.byte_len())
                .map(|pixels| (kind, pixels))
                .ok_or("bfly-ribbon-texture")
        })
        .transpose()?;
    let mut bfly_passes = [None; 4];
    let (pipeline, program) = if let Some(geometry) = geometry {
        let pipeline = match shader {
            PicassoRetainedShader::BflyTrail { history, .. }
                if geometry == bfly::Geometry::MixedFlock && history != BflyHistory::Monochrome =>
            {
                bfly::tagged_mixed_pipeline()
            }
            _ => bfly::pipeline(geometry),
        }
        .ok_or("bfly-patches-shaders-missing")?;
        let layered_wake = shader == PicassoRetainedShader::BflyLayeredWake;
        let primary = ResidentBflyPass {
            pipeline,
            first_control: if layered_wake {
                bfly::LAYERED_CONTROL_VERTICES as u32
            } else {
                0
            },
            control_count: geometry.control_vertices() as u32,
        };
        bfly_passes[0] = Some(primary);
        if shader == PicassoRetainedShader::BflyTwilight {
            bfly_passes[1] = Some(ResidentBflyPass {
                pipeline: bfly::projected_mixed_pipeline()
                    .ok_or("bfly-twilight-outline-shaders-missing")?,
                ..primary
            });
        } else if shader == PicassoRetainedShader::BflySunrise {
            bfly_passes[1] = Some(ResidentBflyPass {
                pipeline: bfly::pipeline(bfly::Geometry::SunriseOutline)
                    .ok_or("bfly-sunrise-outline-shaders-missing")?,
                ..primary
            });
        }
        if matches!(
            shader,
            PicassoRetainedShader::BflyOutlinedInset
                | PicassoRetainedShader::BflyLayered
                | PicassoRetainedShader::BflyLayeredWake
        ) {
            let fill_group = usize::from(layered_wake);
            let fill = if layered_wake {
                ResidentBflyPass {
                    pipeline: bfly::pipeline(bfly::Geometry::InsetFillFlock)
                        .ok_or("bfly-wake-fill-shaders-missing")?,
                    first_control: 0,
                    control_count: bfly::Geometry::InsetFillFlock.control_vertices() as u32,
                }
            } else {
                primary
            };
            bfly_passes[fill_group] = Some(fill);
            bfly_passes[fill_group + 1] = Some(ResidentBflyPass {
                pipeline: bfly::pipeline(bfly::Geometry::InsetOutlineFlock)
                    .ok_or("bfly-outline-shaders-missing")?,
                ..fill
            });
            if layered_wake || shader == PicassoRetainedShader::BflyLayered {
                bfly_passes[fill_group + 2] = Some(ResidentBflyPass {
                    pipeline: bfly::projected_mixed_pipeline().ok_or("bfly-layer-shaders-missing")?,
                    first_control: fill.control_count,
                    control_count: bfly::Geometry::MixedFlock.control_vertices() as u32,
                });
            }
        }
        (*pipeline, None)
    } else {
        let (pipeline, program) = retained_forward_pipeline()?;
        (pipeline, Some(program))
    };
    // Bfly exports user varyings after the VUE header and clip position.
    let bfly_varyings = pipeline.ps.meta.num_varying_inputs;
    let (vertex_bytes, index_bytes) = build_churn_forward_geometry(meshes)?;
    let expanded_index_blob = build_churn_expanded_indices(max_instances)?;
    let index_offset =
        crate::intel::align_up(vertex_bytes.len(), 64).ok_or("churn-native-geometry-layout")?;
    let geometry_bytes = index_offset
        .checked_add(index_bytes.len())
        .ok_or("churn-native-geometry-layout")?;
    let instance_bytes = max_instances
        .checked_mul(trueos_helio::churn::GpuInstanceData::BYTE_LEN)
        .ok_or("churn-native-instance-capacity")?;
    let compacted_bytes = max_instances
        .checked_mul(core::mem::size_of::<u32>())
        .ok_or("churn-native-instance-capacity")?;
    let indirect_bytes = CHURN_FORWARD_DRAW_COUNT
        .checked_mul(trueos_helio::DrawIndexedIndirectArgs::BYTE_LEN)
        .ok_or("churn-native-indirect-capacity")?;
    let expanded_vertex_count = max_instances
        .checked_mul(CHURN_FORWARD_VERTICES_PER_MESH)
        .ok_or("churn-expanded-vertex-capacity")?;
    let expanded_vertex_bytes = expanded_vertex_count
        .checked_mul(core::mem::size_of::<[f32; 3]>())
        .ok_or("churn-expanded-vertex-capacity")?;
    let expanded_index_count = max_instances
        .checked_mul(CHURN_FORWARD_INDICES_PER_MESH)
        .ok_or("churn-expanded-index-capacity")?;
    let vertex_byte_len =
        u32::try_from(vertex_bytes.len()).map_err(|_| "churn-native-geometry-layout")?;
    let index_byte_len =
        u32::try_from(index_bytes.len()).map_err(|_| "churn-native-geometry-layout")?;
    let instance_byte_len =
        u32::try_from(instance_bytes).map_err(|_| "churn-native-instance-capacity")?;
    let compacted_byte_len =
        u32::try_from(compacted_bytes).map_err(|_| "churn-native-instance-capacity")?;
    let expanded_vertex_count_u32 =
        u32::try_from(expanded_vertex_count).map_err(|_| "churn-expanded-vertex-capacity")?;
    let expanded_vertex_byte_len =
        u32::try_from(expanded_vertex_bytes).map_err(|_| "churn-expanded-vertex-capacity")?;
    let expanded_index_count_u32 =
        u32::try_from(expanded_index_count).map_err(|_| "churn-expanded-index-capacity")?;
    let expanded_index_byte_len =
        u32::try_from(expanded_index_blob.len()).map_err(|_| "churn-expanded-index-capacity")?;

    let geometry = allocate_resident_render_buffer_for_carrier(carrier, geometry_bytes)?;
    let expanded_positions =
        match allocate_resident_render_buffer_for_carrier(carrier, expanded_vertex_bytes) {
            Ok(buffer) => buffer,
            Err(error) => {
                let _ = release_resident_render_buffer(&geometry);
                return Err(error);
            }
        };
    let expanded_indices =
        match allocate_resident_render_buffer_for_carrier(carrier, expanded_index_blob.len()) {
            Ok(buffer) => buffer,
            Err(error) => {
                let _ = release_resident_render_buffer(&expanded_positions);
                let _ = release_resident_render_buffer(&geometry);
                return Err(error);
            }
        };
    let camera = match allocate_resident_render_buffer_for_carrier(
        carrier,
        trueos_helio::churn::GpuCameraUniforms::BYTE_LEN,
    ) {
        Ok(buffer) => buffer,
        Err(error) => {
            let _ = release_resident_render_buffer(&expanded_indices);
            let _ = release_resident_render_buffer(&expanded_positions);
            let _ = release_resident_render_buffer(&geometry);
            return Err(error);
        }
    };
    let instances = match allocate_resident_render_buffer_for_carrier(carrier, instance_bytes) {
        Ok(buffer) => buffer,
        Err(error) => {
            let _ = release_resident_render_buffer(&camera);
            let _ = release_resident_render_buffer(&expanded_indices);
            let _ = release_resident_render_buffer(&expanded_positions);
            let _ = release_resident_render_buffer(&geometry);
            return Err(error);
        }
    };
    let compacted_indices =
        match allocate_resident_render_buffer_for_carrier(carrier, compacted_bytes) {
            Ok(buffer) => buffer,
            Err(error) => {
                let _ = release_resident_render_buffer(&instances);
                let _ = release_resident_render_buffer(&camera);
                let _ = release_resident_render_buffer(&expanded_indices);
                let _ = release_resident_render_buffer(&expanded_positions);
                let _ = release_resident_render_buffer(&geometry);
                return Err(error);
            }
        };
    let indirect_args = match allocate_resident_render_buffer_for_carrier(carrier, indirect_bytes) {
        Ok(buffer) => buffer,
        Err(error) => {
            let _ = release_resident_render_buffer(&compacted_indices);
            let _ = release_resident_render_buffer(&instances);
            let _ = release_resident_render_buffer(&camera);
            let _ = release_resident_render_buffer(&expanded_indices);
            let _ = release_resident_render_buffer(&expanded_positions);
            let _ = release_resident_render_buffer(&geometry);
            return Err(error);
        }
    };
    if !geometry.write(0, &vertex_bytes)
        || !geometry.write(index_offset, &index_bytes)
        || !expanded_indices.write(0, &expanded_index_blob)
    {
        let _ = release_resident_render_buffer(&indirect_args);
        let _ = release_resident_render_buffer(&compacted_indices);
        let _ = release_resident_render_buffer(&instances);
        let _ = release_resident_render_buffer(&camera);
        let _ = release_resident_render_buffer(&expanded_indices);
        let _ = release_resident_render_buffer(&expanded_positions);
        let _ = release_resident_render_buffer(&geometry);
        return Err("churn-expanded-geometry-upload");
    }
    geometry.flush();
    expanded_indices.flush();
    let sgvs = program.map_or(
        [bfly::SGVS, bfly::SGVS_2[0], bfly::SGVS_2[1]],
        |program| {
            let sgvs = program.sgvs();
            [sgvs.vf_sgvs_dw1, sgvs.vf_sgvs_2_dw1, sgvs.vf_sgvs_2_dw2]
        },
    );
    let instancing = program.map(|program| program.vf_instancing());
    let native_vf = TriangleNativeDrawContract {
        operation: TriangleNativeDrawOperation::RetainedChurn,
        hardware_admission,
        double_sided: false,
        front_face_clockwise: false,
        vs_storage_bindings: [
            TriangleStorageBufferBinding {
                gpu_addr: camera.gpu_base(),
                byte_len: trueos_helio::churn::GpuCameraUniforms::BYTE_LEN as u32,
            },
            TriangleStorageBufferBinding {
                gpu_addr: instances.gpu_base(),
                byte_len: instance_byte_len,
            },
            TriangleStorageBufferBinding {
                gpu_addr: compacted_indices.gpu_base(),
                byte_len: compacted_byte_len,
            },
        ],
        vf_sgvs_dw1: sgvs[0],
        vf_sgvs_2_dw1: sgvs[1],
        vf_sgvs_2_dw2: sgvs[2],
        vertex_element_count: if program.is_some() { 3 } else { 2 },
        vf_component_packing: [
            program.map_or(bfly::VF_COMPONENT_PACKING, |program| program.vertex_fetch().vf_component_packing_dw0),
            0, 0, 0,
        ],
        vf_instancing: core::array::from_fn(|index| {
            if let Some(state) = instancing.as_ref().and_then(|states| states.get(index)) {
                TriangleVfInstancingState {
                    element_index: state.element_index as u8,
                    enabled: state.enabled,
                    step_rate: state.step_rate,
                }
            } else {
                TriangleVfInstancingState {
                    element_index: index as u8,
                    enabled: false,
                    step_rate: 0,
                }
            }
        }),
        ps_storage_binding: TriangleStorageBufferBinding {
            gpu_addr: 0,
            byte_len: 0,
        },
    };
    let (transform, transform_unavailable_reason) = if shader.bfly_geometry().is_some() {
        (None, None)
    } else {
        match create_resident_churn_transform(max_instances, hardware_admission, carrier) {
            Ok(transform) => (Some(transform), None),
            Err(reason) => {
                crate::log_warn!(
                    target: "render";
                    "helio-transform: optional acceleration unavailable reason={} action=native-cpu-expanded-fallback native_vs_ps=preserved window_admission=preserved\n",
                    reason,
                );
                (None, Some(reason))
            }
        }
    };
    crate::log_info!(
        target: "gpgpu";
        "helio-churn: native-residency geometry=0x{:X}/0x{:X}/0x{:X} camera=0x{:X}/0x{:X}/0x{:X} instances=0x{:X}/0x{:X}/0x{:X} compacted=0x{:X}/0x{:X}/0x{:X} indirect=0x{:X}/0x{:X}/0x{:X} rows={} transform={} address_order=gpu/phys/bytes ppgtt=render0-persistent\n",
        geometry.gpu_base(),
        geometry.storage_phys(),
        geometry.storage_bytes(),
        camera.gpu_base(),
        camera.storage_phys(),
        camera.storage_bytes(),
        instances.gpu_base(),
        instances.storage_phys(),
        instances.storage_bytes(),
        compacted_indices.gpu_base(),
        compacted_indices.storage_phys(),
        compacted_indices.storage_bytes(),
        indirect_args.gpu_base(),
        indirect_args.storage_phys(),
        indirect_args.storage_bytes(),
        max_instances,
        transform.is_some() as u8,
    );
    let mut resident = ResidentChurnForward {
        draw_group_count: AtomicU32::new(CHURN_FORWARD_DRAW_COUNT as u32),
        bfly_instances: AtomicU32::new(bfly::PANEL_SIDE_INSTANCES),
        point_width_raw: AtomicU32::new(0),
        vertex_gpu_addr: geometry.gpu_base(),
        vertex_stride: trueos_helio::churn_forward::VERTEX_STRIDE,
        vertex_format: TriangleVertexFormat::PosNormal,
        vertex_count: (CHURN_FORWARD_MESH_COUNT * CHURN_FORWARD_VERTICES_PER_MESH) as u32,
        vertex_bytes: vertex_byte_len,
        index_gpu_addr: geometry.gpu_base() + index_offset as u64,
        index_count: (CHURN_FORWARD_MESH_COUNT * CHURN_FORWARD_INDICES_PER_MESH) as u32,
        index_bytes: index_byte_len,
        topology: ResidentScenePrimitiveTopology::TriangleList,
        expanded_vertex_count: expanded_vertex_count_u32,
        expanded_vertex_bytes: expanded_vertex_byte_len,
        expanded_index_count: expanded_index_count_u32,
        expanded_index_bytes: expanded_index_byte_len,
        material_rgba: core::array::from_fn(|_| {
            AtomicU32::new(u32::from_le_bytes([255, 255, 255, 255]))
        }),
        pipeline,
        bfly_passes,
        ribbon_texture: None,
        shader,
        sampled_material: false,
        native_vf,
        front_end_contract: TriangleFrontEndContract {
            label: match shader.bfly_geometry() {
                Some(geometry) if geometry.is_filled() => "bfly-patchlist4-quads-v1",
                Some(_) => "bfly-patchlist4-isolines-v1",
                None => "helio-churn-forward-v1",
            },
            two_sided: false,
            vs_urb_output_length_override: Some(program.map_or(bfly::VS_URB_OUTPUT_LENGTH, |_| 1)),
            vs_urb_read_length: program.map_or(bfly::VS_URB_READ_LENGTH, |_| 1),
            sbe_read_offset: program.map_or(u8::from(bfly_varyings != 0), |program| program.fixed_function().sbe_read_offset),
            sbe_read_length: program.map_or(bfly_varyings.div_ceil(2), |program| program.fixed_function().sbe_read_length),
            force_sbe_read_offset: true,
            force_sbe_read_length: true,
            force_vs_with_vf_synthesized_vue: false,
        },
        geometry,
        expanded_positions,
        expanded_indices,
        camera,
        instances,
        compacted_indices,
        indirect_args,
        transform,
        transform_unavailable_reason,
        max_instances,
    };
    if let Some((kind, pixels)) = ribbon_pixels {
        let texture = match allocate_resident_render_buffer_for_carrier(carrier, pixels.len()) {
            Ok(texture) => texture,
            Err(error) => {
                let _ = release_resident_churn_forward(&resident);
                return Err(error);
            }
        };
        if !texture.write_and_flush(0, pixels) {
            let _ = release_resident_render_buffer(&texture);
            let _ = release_resident_churn_forward(&resident);
            return Err("bfly-ribbon-texture-upload");
        }
        crate::log_info!(target: "render";
            "bfly {} resident upload bytes={} gpu=0x{:X}\n",
            kind.label(), pixels.len(), texture.gpu_base(),
        );
        resident.ribbon_texture = Some((kind, texture));
    }
    Ok(resident)
}


/// Create the geometry half of Picasso's retained-transform path.
///
/// The GPU transform artifact and native VS are shared with Helio, but this
/// function deliberately replaces only Churn's bootstrap cube allocation.
/// `vertices` is either immutable Float3 position + Float3 normal (24 bytes)
/// or that pair plus Float2 base-color UV (32 bytes). `indices` is one ordinary
/// triangle-list mesh, and all instance motion stays in GPU-owned
/// seed/instance/indirect buffers. The sampled variant switches to the baked
/// retained-material VS/PS and requires a base-color binding per frame.
pub(crate) fn create_resident_picasso_retained_mesh(
    carrier: PicassoCarrierLease,
    vertices: &[u8],
    indices: &[u32],
    max_instances: usize,
    vertex_stride: u32,
    double_sided: bool,
    topology: ResidentScenePrimitiveTopology,
    shader: PicassoRetainedShader,
    instance_palette: bool,
) -> Result<ResidentChurnForward, &'static str> {
    let maxpix_tornado = shader == PicassoRetainedShader::MaxpixTornado;
    let bfly_geometry = shader.bfly_geometry();
    let bfly_patches = bfly_geometry.is_some();
    if instance_palette && (vertex_stride != 48 || max_instances > 255 || shader != PicassoRetainedShader::Standard) {
        return Err("picasso-instance-palette-contract");
    }
    if maxpix_tornado
        && (vertex_stride != 24
            || max_instances != 1
            || topology != ResidentScenePrimitiveTopology::PointList)
    {
        return Err("maxpix-pointlist-contract");
    }
    if bfly_patches != (topology == ResidentScenePrimitiveTopology::BflyPatchList4)
        || bfly_geometry.is_some_and(|geometry| {
            vertex_stride != 12
                || max_instances != 1
                || !match shader {
                    PicassoRetainedShader::BflyLayered => {
                        crate::intel::shader::bfly_patches::valid_layered_vertices(vertices, indices)
                    }
                    PicassoRetainedShader::BflyLayeredWake => {
                        crate::intel::shader::bfly_patches::valid_layered_wake_vertices(vertices, indices)
                    }
                    _ => geometry.valid_vertices(vertices, indices),
                }
        })
    {
        return Err("bfly-patches-contract");
    }
    let cube_patch = topology == ResidentScenePrimitiveTopology::CubePatchList1;
    if cube_patch
        && (vertex_stride != 12
            || vertices.len() != 12
            || indices.len() != 44
            || indices.iter().any(|&i| i != 0)
            || vertices.iter().any(|&b| b != 0))
    {
        return Err("cube-patch-seed-contract");
    }
    if !matches!(vertex_stride, 24 | 32 | 48) && !((cube_patch || bfly_patches) && vertex_stride == 12) {
        return Err("picasso-retained-vertex-layout");
    }
    let sampled_material = matches!(vertex_stride, 32 | 48);
    let pbr_material = vertex_stride == 48;
    let vertex_stride = vertex_stride as usize;
    if vertices.is_empty()
        || !vertices.len().is_multiple_of(vertex_stride)
        || !topology.accepts_index_count(indices.len())
        || indices
            .iter()
            .any(|index| *index as usize >= vertices.len() / vertex_stride)
    {
        return Err("picasso-retained-geometry-shape");
    }

    let index_bytes = indices
        .len()
        .checked_mul(size_of::<u32>())
        .ok_or("picasso-retained-geometry-size")?;
    let index_offset =
        crate::intel::align_up(vertices.len(), 64).ok_or("picasso-retained-geometry-size")?;
    let geometry_bytes = index_offset
        .checked_add(index_bytes)
        .ok_or("picasso-retained-geometry-size")?;
    let vertex_count = u32::try_from(vertices.len() / vertex_stride)
        .map_err(|_| "picasso-retained-geometry-size")?;
    let index_count = u32::try_from(indices.len()).map_err(|_| "picasso-retained-geometry-size")?;
    let vertex_bytes = u32::try_from(vertices.len()).map_err(|_| "picasso-retained-geometry-size")?;
    let index_byte_len = u32::try_from(index_bytes).map_err(|_| "picasso-retained-geometry-size")?;

    // This performs the standard authenticated shader/compute admission and
    // allocates the persistent GPU seed, instance, compaction, and indirect
    // ranges. Only its synthetic cube geometry is replaced below.
    let mut resident = create_resident_churn_forward_with_admission(
        shader,
        max_instances,
        &bootstrap_churn_meshes(),
        ChurnHardwareAdmission::ValidatedProduction,
        Some(carrier),
    )?;
    resident.native_vf.double_sided = double_sided;
    // glTF's CCW exterior winding reaches this retained surface as clockwise
    // screen-space winding. Keep culling back faces, but name that winding
    // front so the helmet shell—not its interior—survives rasterization.
    resident.native_vf.front_face_clockwise = true;
    if cube_patch {
        resident.pipeline = *crate::intel::shader::patch_cube::pipeline();
        resident.native_vf.vf_sgvs_dw1 = 0xE001_4001;
        resident.native_vf.vf_sgvs_2_dw1 = 0xB001_0001;
        resident.native_vf.vf_sgvs_2_dw2 = 2;
        resident.native_vf.vertex_element_count = 2;
        resident.native_vf.vf_component_packing = [0xa7, 0, 0, 0];
        resident.vertex_stride = 12;
        resident.vertex_format = TriangleVertexFormat::Float3;
        resident.front_end_contract = TriangleFrontEndContract {
            label: "cube-patchlist1-hs3-tri-ds-room-palette-v7",
            two_sided: false,
            vs_urb_output_length_override: Some(1),
            vs_urb_read_length: 1,
            sbe_read_offset: 1,
            sbe_read_length: 1,
            force_sbe_read_offset: true,
            force_sbe_read_length: true,
            force_vs_with_vf_synthesized_vue: false,
        };
    }
    if sampled_material {
        resident.pipeline = picasso_retained_textured_pipeline()?;
        resident.sampled_material = true;
        resident.native_vf.vf_sgvs_dw1 = 0xE002_4002;
        resident.native_vf.vf_sgvs_2_dw1 = 0xB002_0002;
        resident.native_vf.vertex_element_count = 3;
        resident.native_vf.vf_component_packing = [0x0000_0A37, 0, 0, 0];
        resident.front_end_contract = TriangleFrontEndContract {
            label: "picasso-retained-authored-uv-texture-v1",
            two_sided: false,
            vs_urb_output_length_override: Some(2),
            vs_urb_read_length: 1,
            sbe_read_offset: 1,
            sbe_read_length: 1,
            force_sbe_read_offset: true,
            force_sbe_read_length: true,
            force_vs_with_vf_synthesized_vue: false,
        };
        resident.vertex_stride = 32;
        resident.vertex_format = TriangleVertexFormat::PosNormalUv;
    }
    if pbr_material {
        use crate::intel::shader::picasso_retained_pbr as captured;
        resident.pipeline = *crate::intel::shader::picasso_retained_pbr_pipeline();
        resident.native_vf.vf_sgvs_dw1 = captured::VF_SGVS_DW1;
        resident.native_vf.vf_sgvs_2_dw1 = captured::VF_SGVS_2_DW1;
        resident.native_vf.vertex_element_count = 5;
        resident.native_vf.vf_component_packing = [captured::VF_COMPONENT_PACKING, 0, 0, 0];
        resident.front_end_contract = TriangleFrontEndContract {
            label: "picasso-retained-gltf-pbr-v1",
            two_sided: false,
            vs_urb_output_length_override: Some(2),
            vs_urb_read_length: captured::VS_URB_READ_LENGTH,
            sbe_read_offset: captured::SBE_READ_OFFSET,
            sbe_read_length: captured::SBE_READ_LENGTH,
            force_sbe_read_offset: true,
            force_sbe_read_length: true,
            force_vs_with_vf_synthesized_vue: false,
        };
        resident.vertex_stride = 48;
        resident.vertex_format = TriangleVertexFormat::PosNormalUvTangent;
        if instance_palette {
            // Split the existing UV2 payload into two scalar VF elements.
            // R8_UNORM(compacted original index) supplies U per instance;
            // authored V is still per vertex. Packing preserves the exact
            // 14-float input payload expected by the unchanged PBR VS.
            resident.vertex_format = TriangleVertexFormat::PosNormalUvTangentInstancePalette;
            resident.native_vf.vertex_element_count = 6;
            resident.native_vf.vf_sgvs_dw1 = 0xE005_4005;
            resident.native_vf.vf_sgvs_2_dw1 = 0xB005_0005;
            resident.native_vf.vf_component_packing = [0x00AF_1177, 0, 0, 0];
            resident.native_vf.vf_instancing[2] = TriangleVfInstancingState {
                element_index: 2, enabled: true, step_rate: 1,
            };
        }
    }
    if maxpix_tornado {
        use crate::intel::shader::maxpix_tornado as captured;
        resident.pipeline = *captured::pipeline();
        resident.native_vf.vf_sgvs_dw1 = captured::VF_SGVS_DW1;
        resident.native_vf.vf_sgvs_2_dw1 = captured::VF_SGVS_2_DW1;
        resident.native_vf.vf_component_packing = [captured::VF_COMPONENT_PACKING, 0, 0, 0];
        resident.front_end_contract = TriangleFrontEndContract {
            label: "maxpix-tornado-pointlist-v1",
            two_sided: false,
            vs_urb_output_length_override: Some(1),
            vs_urb_read_length: captured::VS_URB_READ_LENGTH,
            sbe_read_offset: captured::SBE_READ_OFFSET,
            sbe_read_length: captured::SBE_READ_LENGTH,
            force_sbe_read_offset: true,
            force_sbe_read_length: true,
            force_vs_with_vf_synthesized_vue: false,
        };
    }
    if bfly_patches {
        resident.vertex_stride = 12;
        resident.vertex_format = TriangleVertexFormat::Float3;
    }
    // Install a valid fallback for bootstrap. Every retained frame replaces
    // this with its live world-to-clip camera before the transform/draw pass;
    // the zeroed Churn allocation would produce clip_position.w == 0.
    const CAMERA_BYTES: usize = trueos_helio::churn::GpuCameraUniforms::BYTE_LEN;
    let mut camera_bytes = [0u8; CAMERA_BYTES];
    for matrix_offset in [0usize, 64, 128, 192, 304] {
        for diagonal in [0usize, 5, 10, 15] {
            let offset = matrix_offset + diagonal * core::mem::size_of::<f32>();
            camera_bytes[offset..offset + 4].copy_from_slice(&1.0f32.to_le_bytes());
        }
    }
    if !resident.camera.write_and_flush(0, &camera_bytes) {
        let _ = release_resident_churn_forward(&resident);
        return Err("picasso-retained-camera-upload");
    }
    let geometry = match allocate_resident_render_buffer_for_carrier(Some(carrier), geometry_bytes)
    {
        Ok(geometry) => geometry,
        Err(error) => {
            let _ = release_resident_churn_forward(&resident);
            return Err(error);
        }
    };
    let mut index_blob = Vec::with_capacity(index_bytes);
    for index in indices {
        index_blob.extend_from_slice(&index.to_le_bytes());
    }
    if !geometry.write(0, vertices) || !geometry.write(index_offset, &index_blob) {
        let _ = release_resident_render_buffer(&geometry);
        let _ = release_resident_churn_forward(&resident);
        return Err("picasso-retained-geometry-upload");
    }
    geometry.flush();

    let old_geometry = core::mem::replace(&mut resident.geometry, geometry);
    // Butterfly passes use immutable ranges. Ordinary retained meshes start
    // with one draw until seed updates publish submeshes.
    let draw_groups = resident.bfly_passes.iter().flatten().count().max(1) as u32;
    resident.draw_group_count.store(draw_groups, Ordering::Release);
    resident.vertex_gpu_addr = resident.geometry.gpu_base();
    resident.vertex_count = vertex_count;
    resident.vertex_bytes = vertex_bytes;
    resident.index_gpu_addr = resident.geometry.gpu_base() + index_offset as u64;
    resident.index_count = index_count;
    resident.index_bytes = index_byte_len;
    resident.topology = topology;
    if !release_resident_render_buffer(&old_geometry) {
        let _ = release_resident_churn_forward(&resident);
        return Err("picasso-retained-bootstrap-release");
    }
    Ok(resident)
}

/// Each group's compaction slots occupy a disjoint prefix-sum range. The GPU
/// consumes these templates to author draw args; no CPU-written instances.
fn picasso_retained_draw_templates(
    index_count: u32,
    seeds: &[v::vgpu::RetainedTransformSeed],
    ranges: &[v::vgpu::RetainedDrawRange],
) -> Result<Vec<[u32; 6]>, &'static str> {
    if seeds.is_empty()
        || seeds.len() > v::vgpu::MAX_RETAINED_SCENE_INSTANCES
        || ranges.is_empty()
        || ranges.len() > v::vgpu::MAX_RETAINED_SCENE_DRAWS
        || ranges.iter().any(|range| {
            range.index_count == 0
                || range
                    .first_index
                    .checked_add(range.index_count)
                    .is_none_or(|end| end > index_count)
        })
    {
        return Err("picasso-retained-draw-ranges");
    }
    let mut capacities = [0u32; v::vgpu::MAX_RETAINED_SCENE_DRAWS];
    for seed in seeds {
        let group = seed.draw_group as usize;
        if group >= ranges.len() || seed.flags >> 16 != capacities[group] {
            return Err("picasso-retained-transform-slots");
        }
        capacities[group] += 1;
    }
    let mut first_instance = 0;
    let mut templates = Vec::with_capacity(ranges.len());
    for (range, capacity) in ranges.iter().zip(capacities) {
        if capacity == 0 {
            return Err("picasso-retained-empty-group");
        }
        // A single atlas/material bundle is shared by all submesh ranges.
        templates.push([
            range.index_count,
            range.first_index,
            0,
            first_instance,
            capacity,
            0,
        ]);
        first_instance += capacity;
    }
    Ok(templates)
}
/// Publish compact TRS rows and submesh ranges for Picasso. The artifact writes
/// the 208-byte matrices, compaction indices, and indexed-indirect command;
/// the CPU never writes transformed vertex positions.
pub(crate) fn update_resident_picasso_retained_transform_seeds(
    resident: &ResidentChurnForward,
    camera: &v::vgpu::RetainedCamera,
    seeds: &[v::vgpu::RetainedTransformSeed],
    draw_ranges: Option<&[v::vgpu::RetainedDrawRange]>,
) -> Result<(), &'static str> {
    // DS applies oriented, uniformly scaled retained instances. HS needs the
    // complete 44-patch range so primitive IDs retain their baked meaning.
    if resident.topology() == ResidentScenePrimitiveTopology::CubePatchList1
        && (seeds.is_empty()
            || draw_ranges.is_some_and(|ranges| {
                ranges.is_empty()
                    || ranges.len() > 2
                    || ranges
                        .iter()
                        .any(|r| r.first_index != 0 || r.index_count != 44)
            })
            || seeds.iter().any(|seed| {
                seed.scale[0] != seed.scale[1]
                    || seed.scale[1] != seed.scale[2]
                    || seed.scale[0] <= 0.0
                    || seed.draw_group > 1
                    || (if seed.flags & 32768 != 0 {
                        seed.draw_group != 0
                    } else {
                        (seed.flags & 512 != 0) != (seed.draw_group == 1)
                    })
            }))
    {
        return Err("cube-patch-uniform-instance-contract");
    }
    const CAMERA_BYTES: usize = 368;
    const SEED_BYTES: usize = 64;
    const TEMPLATE_BYTES: usize = 24;

    fn encode_camera(camera: &v::vgpu::RetainedCamera) -> Result<[u8; CAMERA_BYTES], &'static str> {
        let fields: [&[f32]; 8] = [
            &camera.view,
            &camera.projection,
            &camera.view_projection,
            &camera.inverse_view_projection,
            &camera.position_near,
            &camera.forward_far,
            &camera.jitter_frame,
            &camera.previous_view_projection,
        ];
        if fields
            .iter()
            .flat_map(|values| values.iter())
            .any(|value| !value.is_finite())
        {
            return Err("picasso-retained-camera-finite");
        }
        let mut bytes = [0u8; CAMERA_BYTES];
        let mut offset = 0usize;
        for values in fields {
            for value in values {
                bytes[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
                offset += 4;
            }
        }
        Ok(bytes)
    }

    fn encode_seed(seed: v::vgpu::RetainedTransformSeed) -> [u8; SEED_BYTES] {
        let mut bytes = [0; SEED_BYTES];
        let mut write_f32s = |offset: usize, values: &[f32]| {
            for (index, value) in values.iter().enumerate() {
                let start = offset + index * 4;
                bytes[start..start + 4].copy_from_slice(&value.to_le_bytes());
            }
        };
        write_f32s(0, &seed.translation);
        write_f32s(12, &seed.scale);
        write_f32s(24, &seed.rotation);
        write_f32s(40, &[seed.local_radius]);
        write_f32s(44, &seed.previous_translation);
        bytes[56..60].copy_from_slice(&seed.draw_group.to_le_bytes());
        bytes[60..64].copy_from_slice(&seed.flags.to_le_bytes());
        bytes
    }

    let camera_bytes = encode_camera(camera)?;
    if let Some(geometry) = resident.shader.bfly_geometry() {
        let identity = v::vgpu::RetainedTransformSeed {
            scale: [1.0; 3],
            rotation: [0.0, 0.0, 0.0, 1.0],
            ..Default::default()
        };
        if seeds != [identity] || draw_ranges.is_some() {
            return Err("bfly-patches-fixed-instances");
        }
        let instances = geometry
            .instance_count(camera.previous_view_projection[11])
            .ok_or("bfly-flock-butterfly-count")?;
        if !resident.camera.write_and_flush(0, &camera_bytes) {
            return Err("bfly-patches-camera-upload");
        }
        resident.bfly_instances.store(instances, Ordering::Release);
        return Ok(());
    }
    let transform = resident.transform.as_ref().ok_or(
        resident
            .retained_transform_unavailable_reason()
            .unwrap_or("picasso-retained-transform-unavailable"),
    )?;
    let maxpix = core::ptr::eq(
        resident.pipeline.vs.code.as_ptr(),
        crate::intel::shader::maxpix_tornado::pipeline()
            .vs
            .code
            .as_ptr(),
    );
    let point_width_raw = if maxpix {
        maxpix_point_width_raw(camera.jitter_frame[3]).ok_or("maxpix-point-width-range")?
    } else {
        0
    };
    let default_draw = [v::vgpu::RetainedDrawRange {
        first_index: 0,
        index_count: resident.index_count,
    }];
    let ranges = draw_ranges.unwrap_or(&default_draw);
    if seeds.len() > resident.max_instances
        || ranges.iter().any(|range| {
            !resident
                .topology
                .accepts_index_count(range.index_count as usize)
        })
    {
        return Err("picasso-retained-transform-seeds");
    }
    let templates = picasso_retained_draw_templates(resident.index_count, seeds, ranges)?;
    let row_count = seeds.len() as u32;
    let mut seed_bytes = Vec::with_capacity(seeds.len() * SEED_BYTES);
    for seed in seeds {
        seed_bytes.extend_from_slice(&encode_seed(*seed));
    }
    let mut template_bytes = alloc::vec![0u8; CHURN_FORWARD_DRAW_COUNT * TEMPLATE_BYTES];
    for (group, template) in templates.iter().enumerate() {
        for (word, value) in template.iter().enumerate() {
            let start = group * TEMPLATE_BYTES + word * 4;
            template_bytes[start..start + 4].copy_from_slice(&value.to_le_bytes());
        }
    }
    transform.row_count.store(0, Ordering::Release);
    let dispatch = resident
        .transform_dispatch_for_rows(row_count)
        .ok_or("picasso-retained-transform-dispatch")?;
    // Helio's full-scene validator additionally requires its historical
    // 36-index cube in every draw group. Picasso supplies admitted submesh
    // ranges and leaves unused groups empty, so only
    // validate the geometry-independent dispatch ranges here. The template
    // above is constructed from this resident mesh and the exact row count.
    dispatch
        .validate()
        .map_err(|_| "picasso-retained-transform-contract")?;
    if !resident.camera.write_and_flush(0, &camera_bytes)
        || !transform.seeds.write_and_flush(0, &seed_bytes)
        || !transform.draw_templates.write_and_flush(0, &template_bytes)
    {
        return Err("picasso-retained-transform-upload");
    }
    resident
        .draw_group_count
        .store(ranges.len() as u32, Ordering::Release);
    let previous_width = resident
        .point_width_raw
        .swap(point_width_raw, Ordering::AcqRel);
    if maxpix && previous_width != point_width_raw {
        crate::log_important!(target: "render";
            "maxpix-native: input-contract=pointer-v1 slots=4 point-width-u8.3={} point-width-px={}.{:03} pointer0-active={} pointer0-x={} pointer0-y={}\n",
            point_width_raw, point_width_raw / 8, (point_width_raw % 8) * 125,
            camera.inverse_view_projection[3], camera.inverse_view_projection[0],
            camera.inverse_view_projection[1]);
    }
    transform.row_count.store(row_count, Ordering::Release);
    Ok(())
}

/// Native retained graphics handoff. The preceding GPU pass owns all mutable
/// inputs: 208-byte matrix rows, compacted row indices, and the exact indirect
/// record. Graphics only binds those resident ranges and the immutable mesh.
fn prepare_resident_churn_forward_draw(
    _warm: RenderWarmState,
    resident: &ResidentChurnForward,
    sampled_material: Option<ResidentRetainedMaterial<'_>>,
    group: usize,
    dst_gpu_addr: u64,
    pitch: usize,
    width: usize,
    height: usize,
) -> Option<TriangleDrawPrep> {
    if group >= CHURN_FORWARD_DRAW_COUNT || resident.sampled_material != sampled_material.is_some()
    // This stable rung samples base color only and has no scalar uniform.
    {
        return None;
    }
    let sampled_material = sampled_material.map(|mut material| {
        if let Some(textures) = material.group_base_colors {
            material.base_color = textures[group];
        }
        material
    });
    let bfly = resident.shader.bfly_geometry().is_some();
    let (vertex_count, vertex_buffer_bytes, vertex_gpu_addr, index_buffer) = if bfly {
        let pass = resident.bfly_passes.get(group)?.as_ref()?;
        let index_stride = size_of::<u32>() as u32;
        (
            pass.control_count,
            pass.control_count * resident.vertex_stride,
            resident.vertex_gpu_addr + u64::from(pass.first_control * resident.vertex_stride),
            TriangleIndexBufferPrep {
                index_count: pass.control_count,
                byte_len: pass.control_count * index_stride,
                gpu_addr: resident.index_gpu_addr + u64::from(pass.first_control * index_stride),
            },
        )
    } else {
        (
            resident.vertex_count,
            resident.vertex_bytes,
            resident.vertex_gpu_addr,
            TriangleIndexBufferPrep {
                index_count: resident.index_count,
                byte_len: resident.index_bytes,
                gpu_addr: resident.index_gpu_addr,
            },
        )
    };
    let ribbon_texture = resident.ribbon_texture.as_ref().filter(|_| group == 0);
    let sampled_texture = if let Some((kind, texture)) = ribbon_texture {
        Some(TriangleSampledTextureBinding {
            gpu_addr: texture.gpu_base(),
            width: kind.width(),
            height: kind.height(),
            pitch: kind.pitch(),
            sampler_flags: 0,
            ribbon: Some(*kind),
        })
    } else {
        sampled_material.map(|material| TriangleSampledTextureBinding {
            gpu_addr: material.base_color.storage.gpu_base(),
            width: material.base_color.width,
            height: material.base_color.height,
            pitch: material.base_color.pitch,
            sampler_flags: material.base_color.sampler_flags,
            ribbon: None,
        })
    };
    Some(TriangleDrawPrep {
        vue_capture: false,
        fixed_gl: None,

        voxy_headless: false,
        voxy_figure: false,
        microfont_aa: false,
        vertex_count,
        vertex_stride: resident.vertex_stride,
        vertex_buffer_bytes,
        vertex_format: resident.vertex_format,
        vertex_gpu_addr,
        index_buffer: Some(index_buffer),
        indirect_args_gpu_addr: (!bfly).then_some(
            resident.indirect_args.gpu_base()
                + (group * trueos_helio::DrawIndexedIndirectArgs::BYTE_LEN) as u64,
        ),
        native: Some(resident.native_vf),
        sampled_texture,
        metallic_roughness_texture: sampled_material.and_then(|material| {
            material
                .metallic_roughness
                .map(|texture| TriangleSampledTextureBinding {
                    gpu_addr: texture.storage.gpu_base(),
                    width: texture.width,
                    height: texture.height,
                    pitch: texture.pitch,
                    sampler_flags: texture.sampler_flags,
                    ribbon: None,
                })
        }),
        pbr_material: sampled_material
            .filter(|_| resident.pbr_material())
            .map(|material| TrianglePbrMaterial {
                textures: [
                    material.metallic_roughness,
                    material.emissive,
                    material.occlusion,
                    material.normal,
                ]
                .map(|texture| {
                    texture.map(|texture| TriangleSampledTextureBinding {
                        gpu_addr: texture.storage.gpu_base(),
                        width: texture.width,
                        height: texture.height,
                        pitch: texture.pitch,
                        sampler_flags: texture.sampler_flags,
                        ribbon: None,
                    })
                }),
                parameters: material.parameters,
            }),
        emissive_factor: [0.0; 3],
        state_gpu_addr: GPU_VA_DRAW_STATE_BASE,
        rt_gpu_addr: dst_gpu_addr,
        rt_surface_format: SURFACE_FORMAT_R8G8B8A8_UNORM,
        rt_samples: 1,
        rt_pitch: u32::try_from(pitch).ok()?,
        target_w: u32::try_from(width).ok()?,
        target_h: u32::try_from(height).ok()?,
    })
}

/// Storage-free compatibility graphics half of the retained transformer path.
///
/// Positions and indexed-indirect records are authored by the preceding GPU
/// secondary.  The VS sees only one ordinary Float32x3 VF element; there are
/// deliberately no camera/instance/compaction storage surface bindings and no
/// synthetic instance-ID element on this path.
fn prepare_resident_churn_expanded_draw(
    _warm: RenderWarmState,
    resident: &ResidentChurnForward,
    group: usize,
    dst_gpu_addr: u64,
    pitch: usize,
    width: usize,
    height: usize,
) -> Option<TriangleDrawPrep> {
    if group >= CHURN_FORWARD_DRAW_COUNT
        || resident.expanded_vertex_count == 0
        || resident.expanded_index_count == 0
    {
        return None;
    }
    Some(TriangleDrawPrep {
        vue_capture: false,
        fixed_gl: None,

        voxy_headless: false,
        voxy_figure: false,
        microfont_aa: false,
        vertex_count: resident.expanded_index_count,
        vertex_stride: core::mem::size_of::<[f32; 3]>() as u32,
        vertex_buffer_bytes: resident.expanded_vertex_bytes,
        vertex_format: TriangleVertexFormat::Float3,
        vertex_gpu_addr: resident.expanded_positions.gpu_base(),
        index_buffer: Some(TriangleIndexBufferPrep {
            index_count: resident.expanded_index_count,
            byte_len: resident.expanded_index_bytes,
            gpu_addr: resident.expanded_indices.gpu_base(),
        }),
        indirect_args_gpu_addr: Some(
            resident.indirect_args.gpu_base()
                + (group * trueos_helio::DrawIndexedIndirectArgs::BYTE_LEN) as u64,
        ),
        native: None,
        sampled_texture: None,
        metallic_roughness_texture: None,
        pbr_material: None,
        emissive_factor: [0.0; 3],
        state_gpu_addr: GPU_VA_DRAW_STATE_BASE,
        rt_gpu_addr: dst_gpu_addr,
        rt_surface_format: SURFACE_FORMAT_R8G8B8A8_UNORM,
        rt_samples: 1,
        rt_pitch: u32::try_from(pitch).ok()?,
        target_w: u32::try_from(width).ok()?,
        target_h: u32::try_from(height).ok()?,
    })
}

pub(crate) fn release_resident_churn_forward(resident: &ResidentChurnForward) -> bool {
    let mut released = true;
    if let Some((_, texture)) = &resident.ribbon_texture {
        released &= release_resident_render_buffer(texture);
    }
    released &= release_resident_render_buffer(&resident.indirect_args);
    released &= release_resident_render_buffer(&resident.compacted_indices);
    released &= release_resident_render_buffer(&resident.instances);
    if let Some(transform) = resident.transform.as_ref() {
        released &= release_resident_render_buffer(&transform.hierarchy.row_leaf_nodes);
        released &= release_resident_render_buffer(&transform.hierarchy.dirty_rows);
        released &= release_resident_render_buffer(&transform.hierarchy.dirty_world_nodes);
        released &= release_resident_render_buffer(&transform.hierarchy.dirty_local_nodes);
        released &= release_resident_render_buffer(&transform.hierarchy.world_affines);
        released &= release_resident_render_buffer(&transform.hierarchy.local_affines);
        released &= release_resident_render_buffer(&transform.hierarchy.dynamic_bindings);
        released &= release_resident_render_buffer(&transform.hierarchy.nodes);
        released &= release_resident_render_buffer(&transform.draw_templates);
        released &= release_resident_render_buffer(&transform.seeds);
    }
    released &= release_resident_render_buffer(&resident.camera);
    released &= release_resident_render_buffer(&resident.expanded_indices);
    released &= release_resident_render_buffer(&resident.expanded_positions);
    released &= release_resident_render_buffer(&resident.geometry);
    // `transform_artifact` is a boot-lifetime shared Render-PPGTT mapping.
    // Releasing one pooled Helio instance must not unmap it for another.
    released
}

#[cfg(test)]
mod churn_forward_geometry_tests {
    use super::{
        CHURN_FORWARD_INDICES_PER_MESH, CHURN_FORWARD_MESH_COUNT, CHURN_FORWARD_VERTICES_PER_MESH,
        build_churn_expanded_indices, build_churn_forward_geometry, churn_hierarchy_node_capacity,
        encode_churn_affines, encode_churn_hierarchy_indices, encode_churn_hierarchy_nodes,
    };

    #[test]
    fn encodes_three_local_indexed_pos_normal_cubes() {
        let meshes = core::array::from_fn(|mesh| trueos_helio::churn::MeshDescriptor {
            mesh_id: mesh as u32,
            half_extents: [1.0 + mesh as f32, 2.0, 3.0],
            first_vertex: (mesh * CHURN_FORWARD_VERTICES_PER_MESH) as u32,
            vertex_count: CHURN_FORWARD_VERTICES_PER_MESH as u32,
            first_index: (mesh * CHURN_FORWARD_INDICES_PER_MESH) as u32,
            index_count: CHURN_FORWARD_INDICES_PER_MESH as u32,
            base_vertex: (mesh * CHURN_FORWARD_VERTICES_PER_MESH) as i32,
        });
        let (vertices, indices) = build_churn_forward_geometry(&meshes).unwrap();
        assert_eq!(
            vertices.len(),
            CHURN_FORWARD_MESH_COUNT
                * CHURN_FORWARD_VERTICES_PER_MESH
                * trueos_helio::churn_forward::VERTEX_STRIDE as usize
        );
        assert_eq!(
            indices.len(),
            CHURN_FORWARD_MESH_COUNT * CHURN_FORWARD_INDICES_PER_MESH * core::mem::size_of::<u32>()
        );
        for mesh in 0..CHURN_FORWARD_MESH_COUNT {
            let start = mesh * CHURN_FORWARD_INDICES_PER_MESH * 4;
            let words = indices[start..start + CHURN_FORWARD_INDICES_PER_MESH * 4]
                .chunks_exact(4)
                .map(|word| u32::from_le_bytes(word.try_into().unwrap()))
                .collect::<Vec<_>>();
            assert!(
                words
                    .iter()
                    .all(|&index| index < CHURN_FORWARD_VERTICES_PER_MESH as u32)
            );
            assert_eq!(words.len(), CHURN_FORWARD_INDICES_PER_MESH);
            for face in 0..6 {
                let base = face as u32 * 4;
                assert_eq!(
                    &words[face * 6..face * 6 + 6],
                    &[base, base + 1, base + 2, base, base + 2, base + 3]
                );
            }
        }
    }

    #[test]
    fn repeats_expanded_indices_over_disjoint_float3_slots() {
        let bytes = build_churn_expanded_indices(2).unwrap();
        let words = bytes
            .chunks_exact(4)
            .map(|word| u32::from_le_bytes(word.try_into().unwrap()))
            .collect::<Vec<_>>();
        assert_eq!(words.len(), 2 * CHURN_FORWARD_INDICES_PER_MESH);
        assert_eq!(&words[..6], &[0, 1, 2, 0, 2, 3]);
        assert_eq!(
            &words[CHURN_FORWARD_INDICES_PER_MESH..CHURN_FORWARD_INDICES_PER_MESH + 6],
            &[24, 25, 26, 24, 26, 27]
        );
        assert!(
            words[..CHURN_FORWARD_INDICES_PER_MESH]
                .iter()
                .all(|index| *index < CHURN_FORWARD_VERTICES_PER_MESH as u32)
        );
        assert!(words[CHURN_FORWARD_INDICES_PER_MESH..].iter().all(|index| {
            *index >= CHURN_FORWARD_VERTICES_PER_MESH as u32
                && *index < (CHURN_FORWARD_VERTICES_PER_MESH * 2) as u32
        }));
    }

    #[test]
    fn churn_hierarchy_reserves_one_root_and_one_leaf_per_row() {
        assert_eq!(churn_hierarchy_node_capacity(0), None);
        assert_eq!(churn_hierarchy_node_capacity(1), Some(2));
        assert_eq!(
            churn_hierarchy_node_capacity(crate::intel::gpgpu::GPGPU_HELIO_MAX_ROWS as usize),
            Some(crate::intel::gpgpu::GPGPU_HELIO_MAX_ROWS as usize + 1)
        );
        assert_eq!(
            churn_hierarchy_node_capacity(crate::intel::gpgpu::GPGPU_HELIO_MAX_ROWS as usize + 1),
            None
        );
    }

    #[test]
    fn retained_hierarchy_uploads_have_exact_little_endian_gpu_strides() {
        let nodes = [
            trueos_helio::retained_transform::RetainedTransformNode {
                parent: u32::MAX,
                level: 0,
                local_generation: 1,
                world_generation: 2,
            },
            trueos_helio::retained_transform::RetainedTransformNode {
                parent: 0,
                level: 1,
                local_generation: 3,
                world_generation: 4,
            },
        ];
        let node_bytes = encode_churn_hierarchy_nodes(&nodes);
        assert_eq!(node_bytes.len(), 2 * 16);
        assert_eq!(&node_bytes[0..4], &u32::MAX.to_le_bytes());
        assert_eq!(&node_bytes[16..20], &0u32.to_le_bytes());
        assert_eq!(&node_bytes[28..32], &4u32.to_le_bytes());

        let affine = trueos_helio::retained_transform::Affine3x4 {
            rows: core::array::from_fn(|index| index as f32 + 0.25),
        };
        let affine_bytes = encode_churn_affines(&[affine]);
        assert_eq!(affine_bytes.len(), 48);
        assert_eq!(&affine_bytes[0..4], &0.25f32.to_le_bytes());
        assert_eq!(&affine_bytes[44..48], &11.25f32.to_le_bytes());

        let index_bytes = encode_churn_hierarchy_indices(&[0x1122_3344, 0xAABB_CCDD]);
        assert_eq!(index_bytes.len(), 8);
        assert_eq!(&index_bytes[0..4], &0x1122_3344u32.to_le_bytes());
        assert_eq!(&index_bytes[4..8], &0xAABB_CCDDu32.to_le_bytes());
    }
}

/// Allocate zeroed, page-backed storage and map it once into the persistent
/// render PPGTT resource window. The caller owns the returned mapping until it
/// explicitly releases it; ordinary frame submission never remaps these VAs.
pub(crate) fn allocate_resident_render_buffer(
    bytes: usize,
) -> Result<ResidentRenderBuffer, &'static str> {
    if bytes == 0 {
        return Err("resident-resource-empty");
    }
    if crate::intel::claimed_device().is_none() {
        return Err("no-device");
    }
    let warm = warm_state().ok_or("render-boot-not-ready")?;
    if render_ppgtt_pml4_phys() == 0 || warm.vertex_len == 0 {
        return Err("render-ppgtt");
    }
    let storage_bytes = crate::intel::align_up(bytes, 4096).ok_or("resident-resource-align")?;
    let gpu_base = reserve_persistent_render_gpu_va(storage_bytes).ok_or("resident-resource-va")?;
    // Resident resources are addressed through PPGTT (52-bit physical PTEs).
    // Keep them out of the constrained below-4-GiB DMA aperture.
    let Some((storage_phys, storage_virt)) = crate::dma::alloc_ppgtt(storage_bytes, 4096) else {
        recycle_persistent_render_gpu_va(gpu_base, storage_bytes);
        return Err("resident-resource-alloc");
    };
    unsafe {
        core::ptr::write_bytes(storage_virt, 0, storage_bytes);
    }
    crate::intel::dma_flush(storage_virt, storage_bytes);
    if !map_render_ppgtt_range(gpu_base, storage_phys, storage_bytes) {
        crate::dma::dealloc(storage_virt, storage_bytes);
        recycle_persistent_render_gpu_va(gpu_base, storage_bytes);
        return Err("resident-resource-map");
    }
    Ok(ResidentRenderBuffer {
        storage_phys,
        storage_virt,
        storage_bytes,
        gpu_base,
        carrier: None,
        borrowed: false,
    })
}

/// Import one contiguous owner DMA allocation into Render0's PPGTT without
/// copying or taking ownership of its pages. The vGPU buffer record owns this
/// mapping and releases it only after the buffer can no longer be in flight.
pub(crate) fn import_resident_render_buffer(
    source_phys: u64,
    bytes: usize,
) -> Result<ResidentRenderBuffer, &'static str> {
    if source_phys == 0 || bytes == 0 || !source_phys.is_multiple_of(4096) {
        return Err("resident-import-shape");
    }
    if crate::intel::claimed_device().is_none() {
        return Err("no-device");
    }
    let warm = warm_state().ok_or("render-boot-not-ready")?;
    if render_ppgtt_pml4_phys() == 0 || warm.vertex_len == 0 {
        return Err("render-ppgtt");
    }
    let storage_bytes = crate::intel::align_up(bytes, 4096).ok_or("resident-import-align")?;
    let gpu_base = reserve_persistent_render_gpu_va(storage_bytes).ok_or("resident-import-va")?;
    if !map_render_ppgtt_range(gpu_base, source_phys, storage_bytes) {
        recycle_persistent_render_gpu_va(gpu_base, storage_bytes);
        return Err("resident-import-map");
    }
    Ok(ResidentRenderBuffer {
        storage_phys: source_phys,
        storage_virt: core::ptr::null_mut(),
        storage_bytes,
        gpu_base,
        carrier: None,
        borrowed: true,
    })
}

fn allocate_resident_render_buffer_for_carrier(
    carrier: Option<PicassoCarrierLease>,
    bytes: usize,
) -> Result<ResidentRenderBuffer, &'static str> {
    match carrier {
        Some(carrier) => allocate_picasso_render1_resident_buffer(carrier, bytes),
        None => allocate_resident_render_buffer(bytes),
    }
}

/// Allocate one immutable Picasso resource in the Render1 carrier's private
/// PPGTT.  This is intentionally not a mode on the Render0 allocator: the
/// owner lease is stored with the allocation and governs both mapping and
/// release.
pub(crate) fn allocate_picasso_render1_resident_buffer(
    carrier: PicassoCarrierLease,
    bytes: usize,
) -> Result<ResidentRenderBuffer, &'static str> {
    let storage_bytes = crate::intel::align_up(bytes, 4096).ok_or("picasso-resource-align")?;
    if storage_bytes == 0 {
        return Err("picasso-resource-empty");
    }
    let physical = crate::gpu::physical::physical_device().ok_or("picasso-physical-gpu")?;
    let gpu_base =
        reserve_picasso_render1_resource_va(carrier, storage_bytes).ok_or("picasso-resource-va")?;
    // This allocation is consumed exclusively through the carrier's PPGTT.
    // Do not constrain a large decoded texture to the fragmented below-4-GiB
    // generic DMA pool; Gen12 PPGTT entries accept ordinary system RAM.
    let Some((storage_phys, storage_virt)) = crate::dma::alloc_ppgtt(storage_bytes, 4096) else {
        return Err("picasso-resource-alloc");
    };
    unsafe {
        core::ptr::write_bytes(storage_virt, 0, storage_bytes);
    }
    crate::intel::dma_flush(storage_virt, storage_bytes);
    if !map_picasso_render1_resource_range(carrier, physical, gpu_base, storage_phys, storage_bytes)
    {
        crate::dma::dealloc(storage_virt, storage_bytes);
        return Err("picasso-resource-map");
    }
    Ok(ResidentRenderBuffer {
        storage_phys,
        storage_virt,
        storage_bytes,
        gpu_base,
        carrier: Some(carrier),
        borrowed: false,
    })
}

pub(crate) fn create_resident_sampled_rgba8_texture(
    width: u32,
    height: u32,
    pitch: u32,
    sampler_flags: u32,
    bytes: &[u8],
) -> Result<ResidentSampledTexture, &'static str> {
    create_resident_sampled_rgba8_texture_for_carrier(
        None,
        width,
        height,
        pitch,
        sampler_flags,
        bytes,
    )
}

pub(crate) fn create_picasso_resident_sampled_rgba8_texture(
    carrier: PicassoCarrierLease,
    width: u32,
    height: u32,
    pitch: u32,
    sampler_flags: u32,
    bytes: &[u8],
) -> Result<ResidentSampledTexture, &'static str> {
    create_resident_sampled_rgba8_texture_for_carrier(
        Some(carrier),
        width,
        height,
        pitch,
        sampler_flags,
        bytes,
    )
}

fn create_resident_sampled_rgba8_texture_for_carrier(
    carrier: Option<PicassoCarrierLease>,
    width: u32,
    height: u32,
    pitch: u32,
    sampler_flags: u32,
    bytes: &[u8],
) -> Result<ResidentSampledTexture, &'static str> {
    if width == 0
        || height == 0
        || pitch < width.saturating_mul(4)
        || !pitch.is_multiple_of(4)
        || sampler_flags & !crate::gpu::vgpu::SAMPLER_FLAGS_ALL != 0
        || usize::try_from(u64::from(pitch) * u64::from(height)).ok() != Some(bytes.len())
    {
        return Err("resident-texture-shape");
    }
    let storage = allocate_resident_render_buffer_for_carrier(carrier, bytes.len())?;
    if !storage.write_and_flush(0, bytes) {
        let _ = release_resident_render_buffer(&storage);
        return Err("resident-texture-write");
    }
    Ok(ResidentSampledTexture {
        storage,
        width,
        height,
        pitch,
        sampler_flags,
    })
}

/// Replace a complete owned texture without changing its PPGTT allocation.
/// Caller proves that every preceding GPU sampler reference has retired.
/// Imported/borrowed textures remain immutable through this API.
pub(crate) fn update_resident_sampled_rgba8_texture(
    texture: &mut ResidentSampledTexture,
    bytes: &[u8],
) -> Result<(), &'static str> {
    let expected = (texture.pitch as usize).checked_mul(texture.height as usize);
    if texture.width == 0
        || texture.height == 0
        || texture.width.checked_mul(4).is_none_or(|row| row > texture.pitch)
        || !texture.pitch.is_multiple_of(4)
        || expected != Some(bytes.len())
        || bytes.len() > texture.storage.storage_bytes
        || texture.storage.borrowed
        || texture.storage.storage_virt.is_null()
    {
        return Err("resident-texture-update-shape");
    }
    if !texture.storage.write_and_flush(0, bytes) {
        return Err("resident-texture-update-write");
    }
    Ok(())
}

/// Import an immutable leased source without a CPU readback or pixel copy.
/// Caller pins the producer allocation until exact renderer retirement; an
/// ambiguous submission must retain both this mapping and that producer lease.
pub(crate) fn import_resident_sampled_rgba8_texture(
    source: crate::intel::gpgpu::GpgpuRgba8Surface,
    scanout_cache: bool,
) -> Result<ResidentSampledTexture, &'static str> {
    if !source.is_valid() || !source.phys.is_multiple_of(4096) || !source.bytes.is_multiple_of(4096) {
        return Err("resident-texture-import-shape");
    }
    let gpu_base = reserve_persistent_render_gpu_va(source.bytes).ok_or("resident-resource-va")?;
    let mapped = if scanout_cache {
        map_render_ppgtt_scanout_range(gpu_base, source.phys, source.bytes)
    } else {
        map_render_ppgtt_range(gpu_base, source.phys, source.bytes)
    };
    if !mapped {
        // The PPGTT mapper rolls back leaves on partial installation and
        // unmaps the transaction if verification fails.
        recycle_persistent_render_gpu_va(gpu_base, source.bytes);
        return Err("resident-texture-import-map");
    }
    Ok(ResidentSampledTexture {
        storage: ResidentRenderBuffer {
            storage_phys: source.phys, storage_virt: core::ptr::null_mut(),
            storage_bytes: source.bytes, gpu_base, carrier: None, borrowed: true,
        },
        width: source.width, height: source.height, pitch: source.pitch_bytes,
        sampler_flags: 0,
    })
}

pub(crate) fn release_resident_sampled_texture(texture: &ResidentSampledTexture) -> bool {
    release_resident_render_buffer(&texture.storage)
}

/// Tear down a resident render resource. Spirit intentionally never calls
/// this after publishing its runtime catalog, but failed cold-path loads use
/// it to avoid leaving a partial allocation behind.
pub(crate) fn release_resident_render_buffer(buffer: &ResidentRenderBuffer) -> bool {
    if let Some(carrier) = buffer.carrier() {
        let Some(physical) = crate::gpu::physical::physical_device() else {
            return false;
        };
        if !unmap_picasso_render1_range(carrier, physical, buffer.gpu_base, buffer.storage_bytes) {
            return false;
        }
        crate::dma::dealloc(buffer.storage_virt, buffer.storage_bytes);
        return true;
    }
    if !unmap_render_ppgtt_range(buffer.gpu_base, buffer.storage_bytes) {
        return false;
    }
    if !buffer.borrowed {
        crate::dma::dealloc(buffer.storage_virt, buffer.storage_bytes);
    }
    recycle_persistent_render_gpu_va(buffer.gpu_base, buffer.storage_bytes);
    true
}

fn reserve_persistent_render_gpu_va(bytes: usize) -> Option<u64> {
    let bytes = crate::intel::align_up(bytes, 4096)? as u64;
    {
        let mut free = PERSISTENT_RESOURCE_GPU_VA_FREE.lock();
        if let Some(index) = free
            .iter()
            .position(|(start, end)| end.saturating_sub(*start) >= bytes)
        {
            let (start, end) = free[index];
            let next = start.checked_add(bytes)?;
            if next == end {
                free.swap_remove(index);
            } else {
                free[index].0 = next;
            }
            return Some(start);
        }
    }
    reserve_render_gpu_va_range(
        &PERSISTENT_RESOURCE_GPU_VA_CURSOR,
        GPU_VA_PERSISTENT_RESOURCE_LIMIT,
        bytes,
    )
    .or_else(|| {
        reserve_render_gpu_va_range(
            &PERSISTENT_RESOURCE_GPU_VA_SPILL_CURSOR,
            GPU_VA_PERSISTENT_SPILL_LIMIT,
            bytes,
        )
    })
}

fn reserve_render_gpu_va_range(cursor: &AtomicU64, limit: u64, bytes: u64) -> Option<u64> {
    if bytes == 0 {
        return None;
    }
    loop {
        let current = cursor.load(Ordering::Acquire);
        let aligned = (current.checked_add(4095)?) & !4095;
        let next = aligned.checked_add(bytes)?;
        if next > limit {
            return None;
        }
        if cursor
            .compare_exchange(current, next, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            return Some(aligned);
        }
    }
}

fn recycle_persistent_render_gpu_va(gpu_base: u64, bytes: usize) {
    let Some(bytes) = crate::intel::align_up(bytes, 4096).map(|value| value as u64) else {
        return;
    };
    let Some(end) = gpu_base.checked_add(bytes) else {
        return;
    };
    let mut free = PERSISTENT_RESOURCE_GPU_VA_FREE.lock();
    free.push((gpu_base, end));
    free.sort_unstable_by_key(|range| range.0);
    let mut write = 0usize;
    for read in 0..free.len() {
        let range = free[read];
        if write != 0 && range.0 <= free[write - 1].1 {
            free[write - 1].1 = free[write - 1].1.max(range.1);
        } else {
            free[write] = range;
            write += 1;
        }
    }
    free.truncate(write);
}

fn prepare_triangle_draw_resources_for_resident_font_mesh(
    warm: RenderWarmState,
    dst_gpu_addr: u64,
    pitch: usize,
    rect_w: usize,
    rect_h: usize,
    mesh: &ResidentFontMesh,
) -> Option<TriangleDrawPrep> {
    prepare_triangle_draw_resources_for_resident_font_mesh_with_state_clear(
        warm,
        dst_gpu_addr,
        pitch,
        rect_w,
        rect_h,
        mesh,
        true,
    )
}

fn prepare_triangle_draw_resources_for_scene_resident_mesh(
    warm: RenderWarmState,
    dst_gpu_addr: u64,
    pitch: usize,
    rect_w: usize,
    rect_h: usize,
    mesh: &ResidentFontMesh,
) -> Option<TriangleDrawPrep> {
    prepare_triangle_draw_resources_for_resident_font_mesh_with_state_clear(
        warm,
        dst_gpu_addr,
        pitch,
        rect_w,
        rect_h,
        mesh,
        false,
    )
    .map(|draw| draw.with_indirect_args(mesh.indirect_args_gpu_addr))
}

fn prepare_triangle_draw_resources_for_resident_font_mesh_with_state_clear(
    warm: RenderWarmState,
    dst_gpu_addr: u64,
    pitch: usize,
    rect_w: usize,
    rect_h: usize,
    mesh: &ResidentFontMesh,
    clear_state: bool,
) -> Option<TriangleDrawPrep> {
    if mesh.vertex_count == 0
        || mesh.index_count == 0
        || mesh.vertex_bytes == 0
        || mesh.index_bytes == 0
    {
        return None;
    }
    if clear_state {
        unsafe {
            core::ptr::write_bytes(warm.draw_state_virt, 0, warm.draw_state_len);
        }
        crate::intel::dma_flush(warm.draw_state_virt, warm.draw_state_len);
    }
    Some(TriangleDrawPrep {
        vue_capture: false,
        fixed_gl: None,

        voxy_headless: false,
        voxy_figure: false,
        microfont_aa: false,
        vertex_count: mesh.index_count,
        vertex_stride: mesh.vertex_stride,
        vertex_buffer_bytes: mesh.vertex_bytes,
        vertex_format: mesh.vertex_format,
        vertex_gpu_addr: mesh.vertex_gpu_addr,
        index_buffer: Some(TriangleIndexBufferPrep {
            index_count: mesh.index_count,
            byte_len: mesh.index_bytes,
            gpu_addr: mesh.index_gpu_addr,
        }),
        indirect_args_gpu_addr: None,
        native: None,
        sampled_texture: None,
        metallic_roughness_texture: None,
        pbr_material: None,
        emissive_factor: [0.0; 3],
        state_gpu_addr: GPU_VA_DRAW_STATE_BASE,
        rt_gpu_addr: dst_gpu_addr,
        rt_surface_format: SURFACE_FORMAT_R8G8B8A8_UNORM,
        rt_samples: 1,
        rt_pitch: u32::try_from(pitch).ok()?,
        target_w: u32::try_from(rect_w).ok()?,
        target_h: u32::try_from(rect_h).ok()?,
    })
}

fn prepare_triangle_draw_resources_for_vf_vue_vertex_slice(
    warm: RenderWarmState,
    dst_gpu_addr: u64,
    pitch: usize,
    rect_w: usize,
    rect_h: usize,
    label: &'static str,
    vertices: &[[f32; 3]],
    experiment: StreamoutProofExperiment,
) -> Option<TriangleDrawPrep> {
    let target_w = u32::try_from(rect_w).ok()?;
    let target_h = u32::try_from(rect_h).ok()?;
    let rt_pitch = u32::try_from(pitch).ok()?;
    if vertices.is_empty() || vertices.len() % 3 != 0 {
        return None;
    }
    if warm.vertex_len < vertices.len().saturating_mul(experiment.vertex_bytes()) {
        return None;
    }
    if warm.draw_state_len == 0 {
        return None;
    }

    let vertex_proof = write_vf_vue_vertex_slice(warm, label, vertices, experiment)?;

    unsafe {
        core::ptr::write_bytes(warm.draw_state_virt, 0, warm.draw_state_len);
    }
    crate::intel::dma_flush(warm.draw_state_virt, warm.draw_state_len);

    Some(TriangleDrawPrep {
        vue_capture: false,
        fixed_gl: None,

        voxy_headless: false,
        voxy_figure: false,
        microfont_aa: false,
        vertex_count: vertex_proof.vertex_count,
        vertex_stride: vertex_proof.vertex_stride,
        vertex_buffer_bytes: u32::try_from(vertex_proof.byte_len).ok()?,
        vertex_format: TriangleVertexFormat::Float3,
        vertex_gpu_addr: vertex_proof.gpu_addr,
        index_buffer: None,
        indirect_args_gpu_addr: None,
        native: None,
        sampled_texture: None,
        metallic_roughness_texture: None,
        pbr_material: None,
        emissive_factor: [0.0; 3],
        state_gpu_addr: GPU_VA_DRAW_STATE_BASE,
        rt_gpu_addr: dst_gpu_addr,
        rt_surface_format: SURFACE_FORMAT_R8G8B8A8_UNORM,
        rt_samples: 1,
        rt_pitch,
        target_w,
        target_h,
    })
}

fn write_triangle_vertex_slice(
    warm: RenderWarmState,
    label: &'static str,
    triangle: &[[f32; 3]],
) -> Option<TriangleVertexUploadProof> {
    let byte_len = triangle.len().checked_mul(TRIANGLE_DRAW_VERTEX_STRIDE)?;
    if warm.vertex_len < byte_len || warm.vertex_virt.is_null() {
        return None;
    }

    // This is deliberately only a CPU-side upload proof.
    //
    // Facts proven here:
    //   1. the warm vertex allocation is large enough for three vertices,
    //   2. the CPU can write the canonical triangle bytes,
    //   3. the CPU can read back the exact bytes it wrote,
    //   4. the cache maintenance hook has been issued for that byte range.
    //
    // Facts not proven here:
    //   - the Render0 PPGTT mapping points at this allocation,
    //   - the command streamer consumed 3DSTATE_VERTEX_BUFFERS,
    //   - vertex fetch read these bytes,
    //   - any shader or raster stage produced pixels.
    let vertices = unsafe {
        core::slice::from_raw_parts_mut(
            warm.vertex_virt as *mut f32,
            warm.vertex_len / core::mem::size_of::<f32>(),
        )
    };
    vertices.fill(0.0);

    for (dst, src) in vertices
        .chunks_exact_mut(TRIANGLE_DRAW_VERTEX_DWORDS)
        .take(triangle.len())
        .zip(triangle.iter())
    {
        dst.copy_from_slice(src);
    }

    let readback = unsafe {
        core::slice::from_raw_parts(
            warm.vertex_virt as *const u32,
            triangle.len() * TRIANGLE_DRAW_VERTEX_DWORDS,
        )
    };
    let mut cpu_readback_ok = true;
    for (actual, expected) in readback.iter().zip(triangle.iter().flatten()) {
        if *actual != expected.to_bits() {
            cpu_readback_ok = false;
            break;
        }
    }

    crate::intel::dma_flush(warm.vertex_virt, byte_len);

    let signed_area_2x = (triangle[1][0] - triangle[0][0]) * (triangle[2][1] - triangle[0][1])
        - (triangle[2][0] - triangle[0][0]) * (triangle[1][1] - triangle[0][1]);

    intel_render_focus_log!(
        "vertex-upload-proof accepted={} stage=cpu-write-readback geometry={} bytes={} stride={} count={} gpu=0x{:X} readback_ok={} flush=1 area2={:.3} winding={} v0=[{:.3},{:.3},{:.3}] v1=[{:.3},{:.3},{:.3}] v2=[{:.3},{:.3},{:.3}] does_not_prove=vf_fetch\n",
        cpu_readback_ok as u8,
        label,
        byte_len,
        TRIANGLE_DRAW_VERTEX_STRIDE,
        triangle.len(),
        GPU_VA_VERTEX_BASE,
        cpu_readback_ok as u8,
        signed_area_2x,
        if signed_area_2x >= 0.0 { "ccw" } else { "cw" },
        triangle[0][0],
        triangle[0][1],
        triangle[0][2],
        triangle[1][0],
        triangle[1][1],
        triangle[1][2],
        triangle[2][0],
        triangle[2][1],
        triangle[2][2],
    );

    Some(TriangleVertexUploadProof {
        vertex_count: u32::try_from(triangle.len()).ok()?,
        vertex_stride: TRIANGLE_DRAW_VERTEX_STRIDE as u32,
        byte_len,
        gpu_addr: GPU_VA_VERTEX_BASE,
        signed_area_2x,
        cpu_readback_ok,
    })
}

fn write_vf_vue_vertex_slice(
    warm: RenderWarmState,
    label: &'static str,
    triangle: &[[f32; 3]],
    experiment: StreamoutProofExperiment,
) -> Option<TriangleVertexUploadProof> {
    let vertex_stride = experiment.vertex_bytes();
    let byte_len = triangle.len().checked_mul(vertex_stride)?;
    if warm.vertex_len < byte_len || warm.vertex_virt.is_null() {
        return None;
    }

    let words = unsafe {
        core::slice::from_raw_parts_mut(warm.vertex_virt as *mut u32, warm.vertex_len / 4)
    };
    words.fill(0);

    for (idx, pos) in triangle.iter().enumerate() {
        match experiment {
            StreamoutProofExperiment::PositionSlot0 | StreamoutProofExperiment::PositionSlot1 => {
                let base = idx * 4;
                words[base + 0] = pos[0].to_bits();
                words[base + 1] = pos[1].to_bits();
                words[base + 2] = pos[2].to_bits();
                words[base + 3] = 1.0f32.to_bits();
            }
            StreamoutProofExperiment::PrmVueHeaderPositionSlots01 => {
                let base = idx * 8;
                words[base + 0] = 0;
                words[base + 1] = 0;
                words[base + 2] = 0;
                words[base + 3] = 1.0f32.to_bits();
                words[base + 4] = pos[0].to_bits();
                words[base + 5] = pos[1].to_bits();
                words[base + 6] = pos[2].to_bits();
                words[base + 7] = 1.0f32.to_bits();
                intel_render_focus_log!(
                    "vf-prm-vue-header-source v{} geometry={} header=[0x{:08X},0x{:08X},0x{:08X},0x{:08X}] position_xyzw=[{:.3},{:.3},{:.3},{:.3}]\n",
                    idx,
                    label,
                    words[base + 0],
                    words[base + 1],
                    words[base + 2],
                    words[base + 3],
                    f32::from_bits(words[base + 4]),
                    f32::from_bits(words[base + 5]),
                    f32::from_bits(words[base + 6]),
                    f32::from_bits(words[base + 7]),
                );
            }
            StreamoutProofExperiment::PrmVueHeaderPositionXywzSlots01 => {
                let base = idx * 8;
                words[base + 0] = 0;
                words[base + 1] = 0;
                words[base + 2] = 0;
                words[base + 3] = 1.0f32.to_bits();
                words[base + 4] = pos[0].to_bits();
                words[base + 5] = pos[1].to_bits();
                words[base + 6] = 1.0f32.to_bits();
                words[base + 7] = pos[2].to_bits();
                intel_render_focus_log!(
                    "vf-prm-vue-header-source v{} geometry={} header=[0x{:08X},0x{:08X},0x{:08X},0x{:08X}] position_xywz=[{:.3},{:.3},{:.3},{:.3}]\n",
                    idx,
                    label,
                    words[base + 0],
                    words[base + 1],
                    words[base + 2],
                    words[base + 3],
                    f32::from_bits(words[base + 4]),
                    f32::from_bits(words[base + 5]),
                    f32::from_bits(words[base + 6]),
                    f32::from_bits(words[base + 7]),
                );
            }
            StreamoutProofExperiment::HeaderAndPositionSlots01 => {
                let base = idx * 8;
                words[base + 0] = 0x5155_0000 | idx as u32;
                words[base + 1] = 0x5155_1000 | idx as u32;
                words[base + 2] = 0x5155_2000 | idx as u32;
                words[base + 3] = 0x5155_3000 | idx as u32;
                words[base + 4] = pos[0].to_bits();
                words[base + 5] = pos[1].to_bits();
                words[base + 6] = pos[2].to_bits();
                words[base + 7] = 1.0f32.to_bits();
            }
            StreamoutProofExperiment::PointSizeSlot0PositionSlot1 => {
                let base = idx * 8;
                words[base + 0] = pos[0].to_bits();
                words[base + 1] = pos[1].to_bits();
                words[base + 2] = pos[2].to_bits();
                words[base + 3] = 1.0f32.to_bits();
                words[base + 4] = 64.0f32.to_bits();
                words[base + 5] = 0.0f32.to_bits();
                words[base + 6] = 0.0f32.to_bits();
                words[base + 7] = 0.0f32.to_bits();
            }
        }
    }

    crate::intel::dma_flush(warm.vertex_virt, byte_len);

    let signed_area_2x = (triangle[1][0] - triangle[0][0]) * (triangle[2][1] - triangle[0][1])
        - (triangle[2][0] - triangle[0][0]) * (triangle[1][1] - triangle[0][1]);
    let readback =
        unsafe { core::slice::from_raw_parts(warm.vertex_virt as *const u32, byte_len / 4) };
    let cpu_readback_ok = readback.iter().take(byte_len / 4).any(|word| *word != 0);

    intel_render_focus_log!(
        "vf-vue-upload-proof accepted={} stage=cpu-write-readback geometry={} experiment={} bytes={} stride={} count={} gpu=0x{:X} readback_nonzero={} flush=1 area2={:.3} winding={} slot_contract={} does_not_prove=vf_fetch\n",
        cpu_readback_ok as u8,
        label,
        experiment.label(),
        byte_len,
        vertex_stride,
        triangle.len(),
        GPU_VA_VERTEX_BASE,
        cpu_readback_ok as u8,
        signed_area_2x,
        if signed_area_2x >= 0.0 { "ccw" } else { "cw" },
        experiment.vf_slot_contract(),
    );

    Some(TriangleVertexUploadProof {
        vertex_count: u32::try_from(triangle.len()).ok()?,
        vertex_stride: vertex_stride as u32,
        byte_len,
        gpu_addr: GPU_VA_VERTEX_BASE,
        signed_area_2x,
        cpu_readback_ok,
    })
}

fn prepare_vf_streamout_proof_resources(
    warm: RenderWarmState,
    dst_gpu_addr: u64,
    pitch: usize,
    rect_w: usize,
    rect_h: usize,
    experiment: StreamoutProofExperiment,
    geometry: VfPrimitiveGeometry,
) -> Option<TriangleDrawPrep> {
    let target_w = u32::try_from(rect_w).ok()?;
    let target_h = u32::try_from(rect_h).ok()?;
    let rt_pitch = u32::try_from(pitch).ok()?;
    let tri = geometry.vertices();
    let vertex_stride = experiment.vertex_bytes();
    let vertex_bytes = tri.len() * vertex_stride;
    if warm.vertex_len < vertex_bytes {
        return None;
    }

    let words = unsafe {
        core::slice::from_raw_parts_mut(warm.vertex_virt as *mut u32, warm.vertex_len / 4)
    };
    words.fill(0);

    for (idx, pos) in tri.iter().enumerate() {
        match experiment {
            StreamoutProofExperiment::PositionSlot0 | StreamoutProofExperiment::PositionSlot1 => {
                let base = idx * 4;
                words[base + 0] = pos[0].to_bits();
                words[base + 1] = pos[1].to_bits();
                words[base + 2] = pos[2].to_bits();
                words[base + 3] = 1.0f32.to_bits();
                intel_render_verbose_log!(
                    "vf-streamout-source v{} experiment={} geometry={} raw=[0x{:08X},0x{:08X},0x{:08X},0x{:08X}] pos=[{:.3},{:.3},{:.3},{:.3}]\n",
                    idx,
                    experiment.label(),
                    geometry.label(),
                    words[base + 0],
                    words[base + 1],
                    words[base + 2],
                    words[base + 3],
                    f32::from_bits(words[base + 0]),
                    f32::from_bits(words[base + 1]),
                    f32::from_bits(words[base + 2]),
                    f32::from_bits(words[base + 3]),
                );
            }
            StreamoutProofExperiment::PrmVueHeaderPositionSlots01 => {
                let base = idx * 8;
                words[base + 0] = 0;
                words[base + 1] = 0;
                words[base + 2] = 0;
                words[base + 3] = 1.0f32.to_bits();
                words[base + 4] = pos[0].to_bits();
                words[base + 5] = pos[1].to_bits();
                words[base + 6] = pos[2].to_bits();
                words[base + 7] = 1.0f32.to_bits();
                intel_render_focus_log!(
                    "vf-prm-vue-header-source v{} experiment={} geometry={} header=[0x{:08X},0x{:08X},0x{:08X},0x{:08X}] position_xyzw=[{:.3},{:.3},{:.3},{:.3}]\n",
                    idx,
                    experiment.label(),
                    geometry.label(),
                    words[base + 0],
                    words[base + 1],
                    words[base + 2],
                    words[base + 3],
                    f32::from_bits(words[base + 4]),
                    f32::from_bits(words[base + 5]),
                    f32::from_bits(words[base + 6]),
                    f32::from_bits(words[base + 7]),
                );
            }
            StreamoutProofExperiment::PrmVueHeaderPositionXywzSlots01 => {
                let base = idx * 8;
                words[base + 0] = 0;
                words[base + 1] = 0;
                words[base + 2] = 0;
                words[base + 3] = 1.0f32.to_bits();
                words[base + 4] = pos[0].to_bits();
                words[base + 5] = pos[1].to_bits();
                words[base + 6] = 1.0f32.to_bits();
                words[base + 7] = pos[2].to_bits();
                intel_render_focus_log!(
                    "vf-prm-vue-header-source v{} experiment={} geometry={} header=[0x{:08X},0x{:08X},0x{:08X},0x{:08X}] position_xywz=[{:.3},{:.3},{:.3},{:.3}]\n",
                    idx,
                    experiment.label(),
                    geometry.label(),
                    words[base + 0],
                    words[base + 1],
                    words[base + 2],
                    words[base + 3],
                    f32::from_bits(words[base + 4]),
                    f32::from_bits(words[base + 5]),
                    f32::from_bits(words[base + 6]),
                    f32::from_bits(words[base + 7]),
                );
            }
            StreamoutProofExperiment::HeaderAndPositionSlots01 => {
                let base = idx * 8;
                words[base + 0] = 0x5155_0000 | idx as u32;
                words[base + 1] = 0x5155_1000 | idx as u32;
                words[base + 2] = 0x5155_2000 | idx as u32;
                words[base + 3] = 0x5155_3000 | idx as u32;
                words[base + 4] = pos[0].to_bits();
                words[base + 5] = pos[1].to_bits();
                words[base + 6] = pos[2].to_bits();
                words[base + 7] = 1.0f32.to_bits();
                intel_render_verbose_log!(
                    "vf-streamout-source v{} experiment={} geometry={} hdr=[0x{:08X},0x{:08X},0x{:08X},0x{:08X}] pos=[0x{:08X},0x{:08X},0x{:08X},0x{:08X}] pos_f=[{:.3},{:.3},{:.3},{:.3}]\n",
                    idx,
                    experiment.label(),
                    geometry.label(),
                    words[base + 0],
                    words[base + 1],
                    words[base + 2],
                    words[base + 3],
                    words[base + 4],
                    words[base + 5],
                    words[base + 6],
                    words[base + 7],
                    f32::from_bits(words[base + 4]),
                    f32::from_bits(words[base + 5]),
                    f32::from_bits(words[base + 6]),
                    f32::from_bits(words[base + 7]),
                );
            }
            StreamoutProofExperiment::PointSizeSlot0PositionSlot1 => {
                let base = idx * 8;
                words[base + 0] = pos[0].to_bits();
                words[base + 1] = pos[1].to_bits();
                words[base + 2] = pos[2].to_bits();
                words[base + 3] = 1.0f32.to_bits();
                words[base + 4] = 64.0f32.to_bits();
                words[base + 5] = 0.0f32.to_bits();
                words[base + 6] = 0.0f32.to_bits();
                words[base + 7] = 0.0f32.to_bits();
                intel_render_verbose_log!(
                    "vf-streamout-source v{} experiment={} geometry={} point_size=[0x{:08X},0x{:08X},0x{:08X},0x{:08X}] pos=[0x{:08X},0x{:08X},0x{:08X},0x{:08X}] point_size_f={:.3} pos_f=[{:.3},{:.3},{:.3},{:.3}]\n",
                    idx,
                    experiment.label(),
                    geometry.label(),
                    words[base + 4],
                    words[base + 5],
                    words[base + 6],
                    words[base + 7],
                    words[base + 0],
                    words[base + 1],
                    words[base + 2],
                    words[base + 3],
                    f32::from_bits(words[base + 4]),
                    f32::from_bits(words[base + 0]),
                    f32::from_bits(words[base + 1]),
                    f32::from_bits(words[base + 2]),
                    f32::from_bits(words[base + 3]),
                );
            }
        }
    }

    crate::intel::dma_flush(warm.vertex_virt, vertex_bytes);

    Some(TriangleDrawPrep {
        vue_capture: false,
        fixed_gl: None,

        voxy_headless: false,
        voxy_figure: false,
        microfont_aa: false,
        vertex_count: tri.len() as u32,
        vertex_stride: vertex_stride as u32,
        vertex_buffer_bytes: u32::try_from(vertex_bytes).ok()?,
        vertex_format: TriangleVertexFormat::Float3,
        vertex_gpu_addr: GPU_VA_VERTEX_BASE,
        index_buffer: None,
        indirect_args_gpu_addr: None,
        native: None,
        sampled_texture: None,
        metallic_roughness_texture: None,
        pbr_material: None,
        emissive_factor: [0.0; 3],
        state_gpu_addr: GPU_VA_DRAW_STATE_BASE,
        rt_gpu_addr: dst_gpu_addr,
        rt_surface_format: SURFACE_FORMAT_R8G8B8A8_UNORM,
        rt_samples: 1,
        rt_pitch,
        target_w,
        target_h,
    })
}

fn write_vf_streamout_probe_state(warm: RenderWarmState) -> Result<u32, &'static str> {
    unsafe {
        core::ptr::write_bytes(warm.draw_state_virt, 0, warm.draw_state_len);
    }

    if !device_is_gfx125(warm.device_id) {
        return Ok(0);
    }

    let slice_hash_table_offset = 0x1200usize;
    let end_offset = slice_hash_table_offset
        .checked_add(GFX125_SLICE_HASH_TABLE_BYTES)
        .ok_or("vf-streamout-state-overflow")?;
    if end_offset > warm.draw_state_len {
        return Err("vf-streamout-state-exceeds-state-bo");
    }

    let dwords = unsafe {
        core::slice::from_raw_parts_mut(warm.draw_state_virt as *mut u32, warm.draw_state_len / 4)
    };
    let slice_hash = &mut dwords
        [slice_hash_table_offset / 4..slice_hash_table_offset / 4 + GFX125_SLICE_HASH_TABLE_DWORDS];
    let mut packed = [0u32; GFX125_SLICE_HASH_TABLE_DWORDS];
    gfx125_pack_slice_hash_tables(gfx125_slice_hash_config(warm), &mut packed);
    slice_hash.copy_from_slice(&packed);

    crate::intel::dma_flush(
        unsafe { warm.draw_state_virt.add(slice_hash_table_offset) },
        GFX125_SLICE_HASH_TABLE_BYTES,
    );

    Ok(slice_hash_table_offset as u32)
}

pub(crate) const VOXY_HEADLESS_MAX_STREAM_CAPACITY: usize = ((u32::MAX as usize - 96) / 32) / 3 * 3;
pub(crate) const VOXY_HEADLESS_VERTEX_STRIDE: usize = 32;
const VOXY_HEADLESS_CAMERA_BYTES: usize = 96;

/// Choose one bounded vertex/index capacity. Grow only after the previous
/// producer has retired; the broker owns that lifetime and quota decision.
pub(crate) fn voxy_headless_stream_capacity(vertices: usize, indices: usize) -> Option<usize> {
    let needed = vertices.max(indices);
    if needed == 0 || needed > VOXY_HEADLESS_MAX_STREAM_CAPACITY {
        return None;
    }
    let aligned = needed.checked_add(2)?.checked_div(3)?.checked_mul(3)?;
    Some(aligned.min(VOXY_HEADLESS_MAX_STREAM_CAPACITY))
}

fn voxy_headless_stream_layout(capacity: usize) -> Option<(usize, usize, usize, usize)> {
    if capacity == 0 || capacity > VOXY_HEADLESS_MAX_STREAM_CAPACITY || capacity % 3 != 0 {
        return None;
    }
    let camera_offset = capacity.checked_mul(VOXY_HEADLESS_VERTEX_STRIDE)?;
    let index_offset =
        crate::intel::align_up(camera_offset.checked_add(VOXY_HEADLESS_CAMERA_BYTES)?, 64)?;
    let indirect_offset = crate::intel::align_up(
        index_offset.checked_add(capacity.checked_mul(core::mem::size_of::<u32>())?)?,
        64,
    )?;
    let storage_bytes =
        crate::intel::align_up(indirect_offset.checked_add(DRAW_INDEXED_INDIRECT_BYTES)?, 4096)?;
    Some((camera_offset, index_offset, indirect_offset, storage_bytes))
}

/// Exact resident quota charge, including the padded camera and indirect draw.
pub(crate) fn voxy_headless_stream_storage_bytes(capacity: usize) -> Option<usize> {
    voxy_headless_stream_layout(capacity).map(|layout| layout.3)
}



fn allocate_resident_voxy_headless_streaming_mesh(
    capacity: usize,
) -> Result<ResidentTriangleMesh, &'static str> {
    voxy_headless_stream_layout(capacity).ok_or("voxy-headless-stream-layout")?;
    let mut mesh = create_resident_triangle_mesh_typed_with_capacity::<[f32; 8]>(
        &[],
        &[],
        TriangleVertexFormat::VoxyHeadless,
        None,
        capacity + 3,
        capacity,
    )?;
    mesh.index_count = capacity as u32;
    mesh.index_bytes = (capacity * core::mem::size_of::<u32>()) as u32;
    // VF must exclude the appended constant range. Its location stays at the
    // end of the capacity, independent of this frame's authored vertex count.
    mesh.vertex_count = capacity as u32;
    mesh.vertex_bytes = (capacity * VOXY_HEADLESS_VERTEX_STRIDE) as u32;
    Ok(mesh)
}

fn validate_voxy_headless_stream_mesh_layout(
    mesh: &ResidentTriangleMesh,
) -> Result<(usize, usize, usize, usize), &'static str> {
    let capacity = mesh.vertex_count as usize;
    let (camera_offset, index_offset, indirect_offset, storage_bytes) =
        voxy_headless_stream_layout(capacity).ok_or("voxy-headless-stream-layout")?;
    if mesh.vertex_format != TriangleVertexFormat::VoxyHeadless
        || mesh.vertex_stride as usize != VOXY_HEADLESS_VERTEX_STRIDE
        || mesh.vertex_bytes as usize != camera_offset
        || mesh.index_count as usize != capacity
        || mesh.index_bytes as usize != capacity * core::mem::size_of::<u32>()
        || mesh.storage_virt.is_null()
        || mesh.storage_bytes < storage_bytes
        || mesh.gpu_base == 0
        || mesh.gpu_base & 31 != 0
        || mesh.vertex_gpu_addr != mesh.gpu_base
        || mesh.gpu_base.checked_add(index_offset as u64) != Some(mesh.index_gpu_addr)
        || mesh.gpu_base.checked_add(indirect_offset as u64) != Some(mesh.indirect_args_gpu_addr)
        || mesh.indirect_args_offset != indirect_offset
        || mesh.gpu_base.checked_add(storage_bytes as u64).is_none()
        || (mesh.storage_virt as usize)
            .checked_add(storage_bytes)
            .is_none()
    {
        return Err("voxy-headless-stream-layout");
    }
    Ok((camera_offset, index_offset, indirect_offset, storage_bytes))
}


fn validate_voxy_headless_raw_stream_shape(
    capacity: usize,
    vertex_updates: &[(usize, Vec<u8>)],
    index_updates: &[(usize, Vec<u8>)],
    camera: &[f32; 20],
    live_index_count: u32,
    topology: ResidentScenePrimitiveTopology,
) -> Result<(), &'static str> {
    let (vertex_bytes, _, _, _) =
        voxy_headless_stream_layout(capacity).ok_or("voxy-headless-stream-layout")?;
    let index_bytes = capacity * core::mem::size_of::<u32>();
    if !matches!(
        topology,
        ResidentScenePrimitiveTopology::TriangleList | ResidentScenePrimitiveTopology::LineList
    )
        || !topology.accepts_index_count(live_index_count as usize)
        || live_index_count as usize > capacity
        || camera.iter().any(|value| !value.is_finite())
        || camera[16] <= 0.0
        || camera[17] <= 0.0
        || camera[18] <= 0.0
        || camera[19] <= camera[18]
    {
        return Err("voxy-headless-stream-shape");
    }
    let mut vertex_end = 0;
    for (offset, bytes) in vertex_updates {
        if offset % VOXY_HEADLESS_VERTEX_STRIDE != 0
            || bytes.len() % VOXY_HEADLESS_VERTEX_STRIDE != 0
            || *offset < vertex_end
            || offset
                .checked_add(bytes.len())
                .is_none_or(|end| end > vertex_bytes)
        {
            return Err("voxy-headless-stream-vertex-range");
        }
        vertex_end = offset + bytes.len();
    }
    let mut index_end = 0;
    for (offset, bytes) in index_updates {
        if offset % core::mem::size_of::<u32>() != 0
            || bytes.len() % core::mem::size_of::<u32>() != 0
            || *offset < index_end
            || offset
                .checked_add(bytes.len())
                .is_none_or(|end| end > index_bytes)
            || bytes
                .chunks_exact(4)
                .any(|word| u32::from_le_bytes(word.try_into().unwrap()) as usize >= capacity)
        {
            return Err("voxy-headless-stream-index-range");
        }
        index_end = offset + bytes.len();
    }
    Ok(())
}

pub(crate) struct FixedGlArena {
    pub(crate) storage_phys: u64,
    pub(crate) storage_virt: *mut u8,
    pub(crate) storage_bytes: usize,
    pub(crate) gpu_base: u64,
}

unsafe impl Send for FixedGlArena {}
unsafe impl Sync for FixedGlArena {}

impl FixedGlArena {
    pub(crate) fn bytes(&self) -> usize {
        self.storage_bytes
    }

    pub(crate) fn flush_used(&self, used_bytes: usize) {
        let len = used_bytes.min(self.storage_bytes);
        if len != 0 {
            crate::intel::dma_flush(self.storage_virt, len);
        }
    }

    pub(crate) fn pack_draw_raw(
        &self,
        cursor: &mut usize,
        vertex_src: *const u8,
        vertex_bytes: usize,
        state_src: *const u8,
        index_src: *const u8,
        index_bytes: usize,
        vertex_count: u32,
        index_count: u32,
    ) -> Result<ResidentTriangleMesh, &'static str> {
        let state_bytes = v::vgpu::WC3_FIXED_STATE_BYTES;
        let vertex_off = crate::intel::align_up(*cursor, 64).ok_or("fixed-gl-arena-align")?;
        let state_off = vertex_off
            .checked_add(vertex_bytes)
            .ok_or("fixed-gl-arena-overflow")?;
        let index_off = state_off
            .checked_add(state_bytes)
            .and_then(|end| crate::intel::align_up(end, 64))
            .ok_or("fixed-gl-arena-overflow")?;
        let indirect_off = index_off
            .checked_add(index_bytes)
            .and_then(|end| crate::intel::align_up(end, 64))
            .ok_or("fixed-gl-arena-overflow")?;
        let next_cursor = indirect_off
            .checked_add(DRAW_INDEXED_INDIRECT_BYTES)
            .and_then(|end| crate::intel::align_up(end, 64))
            .ok_or("fixed-gl-arena-overflow")?;
        if next_cursor > self.storage_bytes {
            return Err("fixed-gl-arena-full");
        }
        unsafe {
            core::ptr::copy_nonoverlapping(
                vertex_src,
                self.storage_virt.add(vertex_off),
                vertex_bytes,
            );
            core::ptr::copy_nonoverlapping(
                state_src,
                self.storage_virt.add(state_off),
                state_bytes,
            );
            core::ptr::copy_nonoverlapping(
                index_src,
                self.storage_virt.add(index_off),
                index_bytes,
            );
            for (index, value) in [index_count, 1, 0, 0, 0].into_iter().enumerate() {
                core::ptr::copy_nonoverlapping(
                    value.to_le_bytes().as_ptr(),
                    self.storage_virt
                        .add(indirect_off + index * core::mem::size_of::<u32>()),
                    core::mem::size_of::<u32>(),
                );
            }
        }
        *cursor = next_cursor;
        let gpu_base = self.gpu_base + vertex_off as u64;
        Ok(ResidentTriangleMesh {
            storage_phys: self.storage_phys + vertex_off as u64,
            storage_virt: unsafe { self.storage_virt.add(vertex_off) },
            storage_bytes: next_cursor - vertex_off,
            gpu_base,
            vertex_gpu_addr: gpu_base,
            vertex_count,
            vertex_bytes: u32::try_from(vertex_bytes).map_err(|_| "fixed-gl-vertex-bytes")?,
            vertex_stride: 64,
            vertex_format: TriangleVertexFormat::FixedGl,
            index_gpu_addr: self.gpu_base + index_off as u64,
            index_count,
            index_bytes: u32::try_from(index_bytes).map_err(|_| "fixed-gl-index-bytes")?,
            indirect_args_gpu_addr: self.gpu_base + indirect_off as u64,
            indirect_args_offset: indirect_off - vertex_off,
            carrier: None,
        })
    }
}

pub(crate) fn alloc_fixed_gl_arena(bytes: usize) -> Result<FixedGlArena, &'static str> {
    if crate::intel::claimed_device().is_none() {
        return Err("no-device");
    }
    let warm = warm_state().ok_or("render-boot-not-ready")?;
    if render_ppgtt_pml4_phys() == 0 || warm.vertex_len == 0 {
        return Err("render-ppgtt");
    }
    let storage_bytes = crate::intel::align_up(bytes.max(4096), 4096).ok_or("fixed-gl-arena-bytes")?;
    let gpu_base = reserve_persistent_render_gpu_va(storage_bytes).ok_or("fixed-gl-arena-va")?;
    let Some((storage_phys, storage_virt)) = crate::dma::alloc_ppgtt(storage_bytes, 4096) else {
        recycle_persistent_render_gpu_va(gpu_base, storage_bytes);
        return Err("fixed-gl-arena-alloc");
    };
    if !map_render_ppgtt_range(gpu_base, storage_phys, storage_bytes) {
        crate::dma::dealloc(storage_virt, storage_bytes);
        recycle_persistent_render_gpu_va(gpu_base, storage_bytes);
        return Err("fixed-gl-arena-map");
    }
    Ok(FixedGlArena {
        storage_phys,
        storage_virt,
        storage_bytes,
        gpu_base,
    })
}

pub(crate) fn release_fixed_gl_arena(arena: &FixedGlArena) -> bool {
    if !unmap_render_ppgtt_range(arena.gpu_base, arena.storage_bytes) {
        return false;
    }
    crate::dma::dealloc(arena.storage_virt, arena.storage_bytes);
    recycle_persistent_render_gpu_va(arena.gpu_base, arena.storage_bytes);
    true
}

/// State is appended to the resident vertex allocation and shares its fence/lifetime.
pub(crate) fn create_resident_fixed_gl_mesh(
    vertices: &[[f32; 16]],
    indices: &[u32],
    state: &[f32; 384],
) -> Result<ResidentTriangleMesh, &'static str> {
    if vertices.is_empty()
        || indices.is_empty()
        || indices.len() % 3 != 0
        || vertices.iter().flatten().chain(state.iter()).any(|v| !v.is_finite())
        || indices.iter().any(|i| *i as usize >= vertices.len())
    {
        return Err("fixed-gl-mesh-shape");
    }
    let mut upload = vertices.to_vec();
    for row in state.chunks_exact(16) {
        upload.push(row.try_into().unwrap());
    }
    let mut mesh =
        create_resident_triangle_mesh_typed(&upload, indices, TriangleVertexFormat::FixedGl, None)?;
    mesh.vertex_count = vertices.len() as u32;
    // The allocation also contains state, but VF and the state binding need
    // the authored vertex extent. Otherwise BTI1/BTI2 point past the state.
    mesh.vertex_bytes -= core::mem::size_of_val(state) as u32;
    Ok(mesh)
}

/// Allocate the fixed native layout directly from admitted packed WGPU bytes.
/// The broker must supply every initially drawable vertex/index and validate
/// vertex attributes and indices against the current live vertex extent.
pub(crate) fn create_resident_voxy_headless_streaming_mesh_raw(
    capacity: usize,
    vertex_updates: &[(usize, Vec<u8>)],
    index_updates: &[(usize, Vec<u8>)],
    camera: &[f32; 20],
    live_index_count: u32,
    topology: ResidentScenePrimitiveTopology,
) -> Result<ResidentTriangleMesh, &'static str> {
    if !crate::intel::voxy_headless_target_active() {
        return Err("voxy-headless-target");
    }
    validate_voxy_headless_raw_stream_shape(
        capacity,
        vertex_updates,
        index_updates,
        camera,
        live_index_count,
        topology,
    )?;
    let mesh = allocate_resident_voxy_headless_streaming_mesh(capacity)?;
    if let Err(error) = update_resident_voxy_headless_streaming_mesh_raw(
        &mesh,
        vertex_updates,
        index_updates,
        camera,
        live_index_count,
        topology,
    ) {
        let _ = release_resident_triangle_mesh(&mesh);
        return Err(error);
    }
    Ok(mesh)
}

// Called only after validation, while the broker owns the retired producer's
// exclusive operation lease. Comparing just the supplied range avoids a flush
// for unchanged camera/indirect data without scanning the retained mesh.
fn write_voxy_headless_stream_bytes_if_changed(
    mesh: &ResidentTriangleMesh,
    offset: usize,
    bytes: &[u8],
) {
    if bytes.is_empty() {
        return;
    }
    unsafe {
        let target = mesh.storage_virt.add(offset);
        if core::slice::from_raw_parts(target, bytes.len()) != bytes {
            core::ptr::copy_nonoverlapping(bytes.as_ptr(), target, bytes.len());
            crate::intel::dma_flush(target, bytes.len());
        }
    }
}

/// Apply only admitted dirty ranges to a previously retired producer. Vertex
/// offsets are relative to the native VB (the source's 80-byte camera prefix
/// is excluded); index offsets are relative to the fixed native IB. Each list
/// must be sorted and contain no overlapping ranges. Capacity,
/// camera padding and GPU addresses remain unchanged when live counts vary.
///
/// The broker validates vertex attributes and live-vertex index bounds and
/// supplies newly exposed ranges when a draw grows. It must hold the exclusive
/// operation lease through submission and pin this allocation until retirement.
pub(crate) fn update_resident_voxy_headless_streaming_mesh_raw(
    mesh: &ResidentTriangleMesh,
    vertex_updates: &[(usize, Vec<u8>)],
    index_updates: &[(usize, Vec<u8>)],
    camera: &[f32; 20],
    live_index_count: u32,
    topology: ResidentScenePrimitiveTopology,
) -> Result<(), &'static str> {
    let (camera_offset, index_offset, indirect_offset, _) =
        validate_voxy_headless_stream_mesh_layout(mesh)?;
    // Check the whole transaction before touching even its first valid range.
    validate_voxy_headless_raw_stream_shape(
        mesh.vertex_count as usize,
        vertex_updates,
        index_updates,
        camera,
        live_index_count,
        topology,
    )?;
    for (offset, bytes) in vertex_updates {
        write_voxy_headless_stream_bytes_if_changed(mesh, *offset, bytes);
    }
    for (offset, bytes) in index_updates {
        write_voxy_headless_stream_bytes_if_changed(mesh, index_offset + offset, bytes);
    }
    let camera_bytes = unsafe {
        core::slice::from_raw_parts(camera.as_ptr().cast::<u8>(), core::mem::size_of_val(camera))
    };
    write_voxy_headless_stream_bytes_if_changed(mesh, camera_offset, camera_bytes);
    let mut indirect = [0u8; DRAW_INDEXED_INDIRECT_BYTES];
    for (word, value) in indirect
        .chunks_exact_mut(4)
        .zip([live_index_count, 1, 0, 0, 0])
    {
        word.copy_from_slice(&value.to_le_bytes());
    }
    // Publish the live count only after every addressed dirty range is coherent.
    write_voxy_headless_stream_bytes_if_changed(mesh, indirect_offset, &indirect);
    Ok(())
}

#[cfg(test)]
mod voxy_headless_streaming_tests {
    use super::*;

    fn camera() -> [f32; 20] {
        let mut camera = [0.0; 20];
        camera[4] = 1.0;
        camera[10] = 1.0;
        camera[13] = 1.0;
        camera[16..].copy_from_slice(&[1.5, 16.0 / 9.0, 0.1, 256.0]);
        camera
    }

    fn vertices(count: usize) -> Vec<[f32; 16]> {
        (0..count)
            .map(|index| {
                let mut vertex = [999.0; 16];
                vertex[..8].copy_from_slice(&[index as f32, 2.0, 3.0, 1.0, 0.9, 0.55, 0.25, 1.0]);
                vertex
            })
            .collect()
    }

    fn fixture(capacity: usize, storage: &mut [u8]) -> ResidentTriangleMesh {
        let (camera, index, indirect, bytes) = voxy_headless_stream_layout(capacity).unwrap();
        assert!(storage.len() >= bytes);
        let gpu = 0x2000_0000;
        ResidentTriangleMesh {
            storage_phys: 0x1_0010_0000,
            storage_virt: storage.as_mut_ptr(),
            storage_bytes: bytes,
            gpu_base: gpu,
            vertex_gpu_addr: gpu,
            vertex_count: capacity as u32,
            vertex_bytes: camera as u32,
            vertex_stride: 32,
            vertex_format: TriangleVertexFormat::VoxyHeadless,
            index_gpu_addr: gpu + index as u64,
            index_count: capacity as u32,
            index_bytes: (capacity * 4) as u32,
            indirect_args_gpu_addr: gpu + indirect as u64,
            indirect_args_offset: indirect,
            carrier: None,
        }
    }

    #[test]
    fn capacity_selection_and_resident_quota_are_bounded() {
        assert_eq!(voxy_headless_stream_capacity(540, 540), Some(540));
        assert_eq!(voxy_headless_stream_capacity(576, 576), Some(576));
        assert_eq!(voxy_headless_stream_capacity(3, 6), Some(6));
        assert_eq!(voxy_headless_stream_capacity(600_000, 600_000), Some(600_000));
        assert_eq!(voxy_headless_stream_capacity(780_000, 780_000), Some(780_000));
        assert_eq!(voxy_headless_stream_capacity(1_200_000, 1_200_000), Some(1_200_000));
        assert_eq!(voxy_headless_stream_capacity(6_000_000, 6_000_000), Some(6_000_000));
        for count in [0, VOXY_HEADLESS_MAX_STREAM_CAPACITY + 1, usize::MAX] {
            assert_eq!(voxy_headless_stream_capacity(count, count), None);
        }

        assert_eq!(
            voxy_headless_stream_layout(780_000),
            Some((24_960_000, 24_960_128, 28_080_128, 28_082_176))
        );
        assert_eq!(voxy_headless_stream_storage_bytes(780_000), Some(28_082_176));
        for capacity in [0, 4, VOXY_HEADLESS_MAX_STREAM_CAPACITY + 3, usize::MAX] {
            assert!(voxy_headless_stream_storage_bytes(capacity).is_none());
        }
    }

    #[test]
    fn raw_stream_validates_native_line_and_triangle_counts() {
        let camera = camera();
        let empty = [];
        let triangle = ResidentScenePrimitiveTopology::TriangleList;
        let line = ResidentScenePrimitiveTopology::LineList;
        assert!(validate_voxy_headless_raw_stream_shape(6, &empty, &empty, &camera, 2, line).is_ok());
        assert!(validate_voxy_headless_raw_stream_shape(6, &empty, &empty, &camera, 3, line).is_err());
        assert!(validate_voxy_headless_raw_stream_shape(6, &empty, &empty, &camera, 3, triangle).is_ok());
        assert!(validate_voxy_headless_raw_stream_shape(6, &empty, &empty, &camera, 2, triangle).is_err());
        assert!(validate_voxy_headless_raw_stream_shape(6, &empty, &empty, &camera, 0, line).is_err());
        assert!(validate_voxy_headless_raw_stream_shape(6, &empty, &empty, &camera, 8, line).is_err());
    }

    #[test]
    fn changing_live_counts_keeps_camera_index_and_indirect_addresses_fixed() {
        let capacity = 1026;
        let (camera_offset, index_offset, indirect_offset, bytes) =
            voxy_headless_stream_layout(capacity).unwrap();
        let mut storage = vec![0xAD; bytes];
        let mesh = fixture(capacity, &mut storage);
        for count in [540, 576, 3] {
            let vertices = vertices(count);
            let indices: Vec<u32> = (0..count as u32).collect();
            let mut camera = camera();
            camera[0] = count as f32;
            update_resident_voxy_headless_streaming_mesh(&mesh, &vertices, &indices, &camera)
                .unwrap();
            assert_eq!(mesh.vertex_count, capacity as u32);
            assert_eq!(mesh.index_count, capacity as u32);
            assert_eq!(mesh.vertex_bytes as usize, capacity * 32);
            assert_eq!(mesh.index_gpu_addr, mesh.gpu_base + index_offset as u64);
            assert_eq!(mesh.indirect_args_gpu_addr, mesh.gpu_base + indirect_offset as u64);
            for (component, expected) in vertices[0][..8].iter().enumerate() {
                assert_eq!(&storage[component * 4..component * 4 + 4], &expected.to_le_bytes());
            }
            for (component, expected) in camera.iter().enumerate() {
                let at = camera_offset + component * 4;
                assert_eq!(&storage[at..at + 4], &expected.to_le_bytes());
            }
            assert_eq!(&storage[camera_offset + 80..camera_offset + 96], &[0; 16]);
            assert_eq!(
                &storage[index_offset..index_offset + count * 4],
                &indices
                    .iter()
                    .flat_map(|i| i.to_le_bytes())
                    .collect::<Vec<_>>()
            );
            let words = [count as u32, 1, 0, 0, 0];
            assert_eq!(
                &storage[indirect_offset..indirect_offset + 20],
                &words
                    .iter()
                    .flat_map(|i| i.to_le_bytes())
                    .collect::<Vec<_>>()
            );
        }
        // Unused capacity is neither uploaded nor included in the live draw.
        assert!(storage[576 * 32..camera_offset].iter().all(|b| *b == 0xAD));
    }

    #[test]
    fn rejected_updates_do_not_modify_any_resident_bytes() {
        let mut storage = vec![0xAD; voxy_headless_stream_storage_bytes(6).unwrap()];
        let mut mesh = fixture(6, &mut storage);
        let original = storage.clone();
        let valid = vertices(3);
        let camera = camera();
        for bad_indices in [&[0, 1, 3][..], &[0, 1][..], &[][..], &[0; 9][..]] {
            assert!(
                update_resident_voxy_headless_streaming_mesh(&mesh, &valid, bad_indices, &camera)
                    .is_err()
            );
            assert_eq!(storage, original);
        }
        for component in [0, 7, 15] {
            let mut bad = valid.clone();
            bad[0][component] = f32::NAN;
            assert!(
                update_resident_voxy_headless_streaming_mesh(&mesh, &bad, &[0, 1, 2], &camera)
                    .is_err()
            );
            assert_eq!(storage, original);
        }
        assert!(
            update_resident_voxy_headless_streaming_mesh(&mesh, &vertices(7), &[0, 1, 2], &camera)
                .is_err()
        );
        for component in [0, 19] {
            let mut bad = camera;
            bad[component] = f32::INFINITY;
            assert!(
                update_resident_voxy_headless_streaming_mesh(&mesh, &valid, &[0, 1, 2], &bad)
                    .is_err()
            );
            assert_eq!(storage, original);
        }
        mesh.vertex_stride = 64;
        assert!(
            update_resident_voxy_headless_streaming_mesh(&mesh, &valid, &[0, 1, 2], &camera)
                .is_err()
        );
        mesh.vertex_stride = 32;
        mesh.index_gpu_addr += 64;
        assert!(
            update_resident_voxy_headless_streaming_mesh(&mesh, &valid, &[0, 1, 2], &camera)
                .is_err()
        );
        mesh.index_gpu_addr -= 64;
        mesh.indirect_args_offset += 64;
        assert!(
            update_resident_voxy_headless_streaming_mesh(&mesh, &valid, &[0, 1, 2], &camera)
                .is_err()
        );
        assert_eq!(storage, original);
    }
}

/// Append the original uniform blocks to the packed mesh. One resident
/// allocation pins geometry and pose through the exact Render0 completion.
pub(crate) fn create_resident_voxy_figure_mesh(
    vertices: &[[u32; 2]],
    indices: &[u32],
    state: &[u8; v::vgpu::VOXY_FIGURE_STATE_BYTES],
) -> Result<ResidentTriangleMesh, &'static str> {
    if !crate::intel::voxy_figure_target_active() {
        return Err("voxy-figure-target");
    }
    if vertices.is_empty()
        || vertices.len() % 4 != 0
        || indices.is_empty()
        || indices.len() % 3 != 0
        || indices.iter().any(|i| *i as usize >= vertices.len())
    {
        return Err("voxy-figure-mesh-shape");
    }
    let mut upload = vertices.to_vec();
    for raw in state.chunks_exact(8) {
        upload.push([
            u32::from_le_bytes(raw[..4].try_into().unwrap()),
            u32::from_le_bytes(raw[4..].try_into().unwrap()),
        ]);
    }
    let mut mesh = create_resident_triangle_mesh_typed(
        &upload,
        indices,
        TriangleVertexFormat::VoxyFigure,
        None,
    )?;
    mesh.vertex_count = vertices.len() as u32;
    mesh.vertex_bytes = (vertices.len() * 8) as u32;
    Ok(mesh)
}
