/// Result of a retired Render0 color-sampler test using two persistent texels.
#[derive(Debug)]
pub(crate) struct ShaderControlProof {
    pub(crate) samples: usize,
    pub(crate) write_p50_ns: u64,
    pub(crate) write_p95_ns: u64,
    pub(crate) draw_p50_ns: u64,
    pub(crate) draw_p95_ns: u64,
    pub(crate) last_release_sequence: u64,
}

// Only one diagnostic can own this test at a time. An ambiguous retirement
// retains the resources and disables further allocations by this probe.
static SHADER_CONTROL_PROBE_QUARANTINED: Mutex<shader_control_quarantine::ShaderControlQuarantine> =
    Mutex::new(shader_control_quarantine::ShaderControlQuarantine::new());

/// Test CPU cache publication followed by a shader sample of the same memory.
/// Each draw must retire before the CPU reads the result or reuses a slot.
pub(crate) fn probe_shader_control() -> Result<ShaderControlProof, &'static str> {
    use crate::{
        chronos::monotonic_nanos, graphics::primitives::UiSurfaceFormat,
        intel::gpgpu::GpgpuRgba8Surface, r::ui_surface,
    };

    const EXTENT: u32 = 16;
    const SAMPLES: usize = 24;
    const CLEAR: [u8; 4] = [0; 4];
    const VERTICES: [[f32; 5]; 4] = [
        [-0.5, -0.5, 0.5, 0.5, 0.5],
        [0.5, -0.5, 0.5, 0.5, 0.5],
        [-0.5, 0.5, 0.5, 0.5, 0.5],
        [0.5, 0.5, 0.5, 0.5, 0.5],
    ];
    const INDICES: [u32; 6] = [0, 1, 2, 2, 1, 3];

    let dev = crate::intel::claimed_device().ok_or("no-device")?;
    let physical = crate::pci::config_read_u32(dev.bus, dev.slot, dev.function, 0);
    let revision = crate::pci::config_read_u32(dev.bus, dev.slot, dev.function, 8) as u8;
    if !matches!(
        (physical, revision),
        (0x4680_8086, 0x0C) | (0xA780_8086, 0x04)
    ) || (dev.device_id, dev.revision_id) != ((physical >> 16) as u16, revision)
    {
        return Err("shader-control-probe-requires-physical-adls-or-rpls");
    }
    let mut quarantined = SHADER_CONTROL_PROBE_QUARANTINED
        .try_lock()
        .ok_or("shader-control-probe-busy")?;
    quarantined.begin()?;

    let mut mesh = None;
    let mut slots = [None, None];
    let mut target = None;
    let mut target_access = None;
    let mut retired = true;
    let result = (|| {
        mesh = Some(create_resident_textured_triangle_mesh(&VERTICES, &INDICES)?);
        for slot in &mut slots {
            *slot = Some(create_resident_sampled_rgba8_texture(1, 1, 4, 0, &CLEAR)?);
        }
        let allocation = ui_surface::create_gpu_full_overwrite_surface(
            EXTENT,
            EXTENT,
            UiSurfaceFormat::Rgba8888,
        )
        .map_err(|_| "shader-control-probe-target-alloc")?;
        target = Some(allocation);
        let access =
            ui_surface::rgba_access(allocation).ok_or("shader-control-probe-target-access")?;
        target_access = Some(access);
        if [access.width, access.height] != [EXTENT; 2] || access.pitch < EXTENT * 4 {
            return Err("shader-control-probe-target-shape");
        }
        let output = GpgpuRgba8Surface::new(
            access.phys,
            access.gpu,
            access.byte_len,
            access.width,
            access.height,
            access.pitch,
        )
        .ok_or("shader-control-probe-target")?;
        // Install the output alias once, before the timed writes and draws.
        prepare_resident_scene_direct_ui4_target(output)?;
        let mut writes = [0; SAMPLES];
        let mut draws = [0; SAMPLES];
        let mut last_release_sequence = 0;
        let mesh = mesh.as_ref().unwrap();
        for index in 0..SAMPLES {
            let generation = (index + 1) as u8;
            let color = [
                23 + 9 * generation,
                251 - 7 * generation,
                19 + 5 * generation,
                255,
            ];
            let slot_index = index % 2;
            let slot = slots[slot_index].as_mut().unwrap();
            let write_started = monotonic_nanos();
            update_resident_sampled_rgba8_texture(slot, &color)?;
            writes[index] = monotonic_nanos().saturating_sub(write_started);
            let draw = ResidentSceneDraw {
                mesh,
                depth_flags: None,
                rgba: [255; 4],
                sampled_texture: Some(slot),
                fragment_contract: ResidentSceneFragmentContract::ClipPosition3UvTextureCopy,
                viewport_translation_px: [0.0; 2],
                topology: ResidentScenePrimitiveTopology::TriangleList,
                point_width_px: 0,
                line_width_px: 0.0,
                clip_adjacency: false,
            };
            retired = false;
            let draw_started = monotonic_nanos();
            let frame = render_resident_indexed_scene_frame_premultiplied_direct_to_surface(
                &[draw],
                Some(CLEAR),
                output,
                false,
            );
            draws[index] = monotonic_nanos().saturating_sub(draw_started);
            let frame = match frame {
                Err(reason @ ("render-busy" | "render-storage-busy")) => {
                    retired = true;
                    return Err(reason);
                }
                frame => frame?,
            };
            if let Some(error) = frame.completion_error() {
                return Err(error);
            }
            let release = frame
                .release_fence
                .filter(|release| release.matches(output.phys, output.bytes))
                .ok_or("shader-control-probe-release")?;
            retired = true;
            if frame.completed_draws != 1 || release.sequence() <= last_release_sequence {
                return Err("shader-control-probe-release-order");
            }
            last_release_sequence = release.sequence();
            crate::intel::dma_flush(access.virt, access.byte_len);
            for y in 0..EXTENT as usize {
                for x in 0..EXTENT as usize {
                    let expected = if (4..12).contains(&x) && (4..12).contains(&y) {
                        color
                    } else {
                        CLEAR
                    };
                    let address = unsafe { access.virt.add(y * access.pitch as usize + x * 4) };
                    let pixel = unsafe { core::ptr::read_volatile(address.cast::<[u8; 4]>()) };
                    if pixel != expected {
                        crate::log_warn!(target: "render";
                            "shader-control-probe: generation={} slot={} pixel={},{} expected={:?} actual={:?}\n",
                            generation, slot_index, x, y, expected, pixel);
                        return Err("shader-control-probe-pixels");
                    }
                }
            }
        }
        writes.sort_unstable();
        draws.sort_unstable();
        let p50 = (SAMPLES * 50).div_ceil(100) - 1;
        let p95 = (SAMPLES * 95).div_ceil(100) - 1;
        Ok(ShaderControlProof {
            samples: SAMPLES,
            write_p50_ns: writes[p50],
            write_p95_ns: writes[p95],
            draw_p50_ns: draws[p50],
            draw_p95_ns: draws[p95],
            last_release_sequence,
        })
    })();

    // Unmapping serializes translation changes. Only the exact release
    // above proves that the shader and render-target accesses have finished.
    if !retired {
        quarantined.ambiguous_retirement();
        crate::log_error!(target: "render";
            "shader-control-probe: retirement uncertain; retaining input and output mappings\n");
        return result;
    }
    let target_released = target.is_none_or(|allocation| {
        target_access.is_none_or(|access| {
            release_render0_resident_scene_direct_ui4_target(access.phys, access.byte_len)
        }) && ui_surface::destroy_surface(allocation)
    });
    let slots_released = slots.iter().flatten().fold(true, |released, texture| {
        release_resident_sampled_texture(texture) && released
    });
    let mesh_released = mesh.as_ref().is_none_or(release_resident_triangle_mesh);
    if !(target_released && slots_released && mesh_released) {
        quarantined.ambiguous_retirement();
        return Err("shader-control-probe-cleanup");
    }
    result
}
