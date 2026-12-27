//! Opaque vGPU C ABI and guest transport selection.

use crate::gpu::vgpu::{
    self, BufferHandle, Capabilities, DeviceHandle, Principal, QueueClass, QueueHandle,
    RenderPipelineHandle, ShaderModuleHandle, SurfaceHandle,
};

fn queue_class(raw: u32) -> Result<QueueClass, i32> {
    match raw {
        1 => Ok(QueueClass::Render),
        2 => Ok(QueueClass::Compute),
        3 => Ok(QueueClass::Copy),
        _ => Err(-95),
    }
}

/// Principal for a call that is already executing inside the kernel.
///
/// A Hull Blueprint normally reaches this file while running on its VMX
/// guest stack and therefore takes the vmcall transport below. `pthread`
/// jobs are different: the guest closure runs on a background service-lane
/// stack, while `kernel_task_domain` retains the owning VM. Those calls must
/// address the same tenant broker records, not fall through to HostRuntime.
pub(super) fn direct_principal() -> Principal {
    crate::hv::current_guest_execution_context_vm_id()
        .map(|vm_id| Principal::HullGuest(vm_id as u16))
        .unwrap_or(Principal::HostRuntime)
}

pub(crate) fn broker_scalar_f32_v1(
    principal: Principal,
    device: u64,
    code: u64,
    bytes: usize,
    a: u32,
    b: u32,
) -> Result<u32, i32> {
    vgpu::call_native_scalar_f32_v1(
        principal,
        DeviceHandle::from_raw(device),
        BufferHandle::from_raw(code),
        bytes,
        a,
        b,
    )
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn trueos_cabi_vgpu_scalar_f32_v1(
    device: u64,
    code: u64,
    bytes: usize,
    a: f32,
    b: f32,
    out: *mut f32,
) -> i32 {
    if out.is_null() || bytes > crate::gpu::native_xelp::MAX_CODE_BYTES {
        return -22;
    }
    let result = if crate::hv::current_hull_guest_context_vm_id().is_some() {
        let mut request = [0u8; 12];
        request[..4].copy_from_slice(&(bytes as u32).to_le_bytes());
        request[4..8].copy_from_slice(&a.to_bits().to_le_bytes());
        request[8..].copy_from_slice(&b.to_bits().to_le_bytes());
        let mut reply = [0u8; 4];
        let (status, rc) = trueos_vm::vmcall::call_with_payload(
            trueos_vm::vmcall::OP_BP_VGPU_SCALAR_F32_V1,
            device,
            code,
            &request,
            &mut reply,
        );
        if status != trueos_vm::vmcall::STATUS_OK {
            Err(-5)
        } else if rc as i64 != 0 {
            Err(rc as i64 as i32)
        } else {
            Ok(u32::from_le_bytes(reply))
        }
    } else {
        broker_scalar_f32_v1(direct_principal(), device, code, bytes, a.to_bits(), b.to_bits())
    };
    match result {
        Ok(bits) => {
            unsafe {
                out.write(f32::from_bits(bits));
            }
            0
        }
        Err(rc) => rc,
    }
}

pub(crate) fn broker_flux_flash_attn_f32_v1(
    principal: Principal,
    device: u64,
    req: v::vgpu::FluxFlashAttnF32V1,
) -> i32 {
    if req.reserved != 0 {
        return -22;
    }
    let (Ok(q_offset), Ok(k_offset), Ok(v_offset), Ok(out_offset)) = (
        usize::try_from(req.q_offset),
        usize::try_from(req.k_offset),
        usize::try_from(req.v_offset),
        usize::try_from(req.out_offset),
    ) else {
        return -22;
    };
    vgpu::call_flux_flash_attn_f32_v1(
        principal,
        DeviceHandle::from_raw(device),
        BufferHandle::from_raw(req.arena_buffer),
        q_offset,
        k_offset,
        v_offset,
        out_offset,
        req.heads,
        req.seq_len,
        f32::from_bits(req.scale_bits),
    )
    .map(|()| 0)
    .unwrap_or_else(|rc| rc)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn trueos_cabi_vgpu_flux_flash_attn_f32_v1(
    device: u64,
    req: *const v::vgpu::FluxFlashAttnF32V1,
) -> i32 {
    if req.is_null() {
        return -14;
    }
    let req = unsafe { req.read() };
    if crate::hv::current_hull_guest_context_vm_id().is_some() {
        let payload = unsafe {
            core::slice::from_raw_parts(
                (&req as *const v::vgpu::FluxFlashAttnF32V1).cast::<u8>(),
                core::mem::size_of::<v::vgpu::FluxFlashAttnF32V1>(),
            )
        };
        guest_rc(
            trueos_vm::vmcall::OP_BP_VGPU_FLUX_FLASH_ATTN_F32_V1,
            device,
            0,
            payload,
        )
    } else {
        broker_flux_flash_attn_f32_v1(direct_principal(), device, req)
    }
}

pub(crate) fn broker_flux_q8_matmul_dp4a_v1(
    principal: Principal,
    device: u64,
    req: v::vgpu::FluxQ8MatmulDp4aV1,
) -> i32 {
    if req.reserved != 0 {
        return -22;
    }
    let (Ok(tiles_offset), Ok(lhs_offset), Ok(out_offset)) = (
        usize::try_from(req.tiles_offset),
        usize::try_from(req.lhs_offset),
        usize::try_from(req.out_offset),
    ) else {
        return -22;
    };
    vgpu::call_flux_q8_matmul_dp4a_v1(
        principal,
        DeviceHandle::from_raw(device),
        BufferHandle::from_raw(req.arena_buffer),
        tiles_offset,
        lhs_offset,
        out_offset,
        req.m,
        req.kb,
        req.n,
    )
    .map(|()| 0)
    .unwrap_or_else(|rc| rc)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn trueos_cabi_vgpu_flux_q8_matmul_dp4a_v1(
    device: u64,
    req: *const v::vgpu::FluxQ8MatmulDp4aV1,
) -> i32 {
    if req.is_null() {
        return -14;
    }
    let req = unsafe { req.read() };
    if crate::hv::current_hull_guest_context_vm_id().is_some() {
        let payload = unsafe {
            core::slice::from_raw_parts(
                (&req as *const v::vgpu::FluxQ8MatmulDp4aV1).cast::<u8>(),
                core::mem::size_of::<v::vgpu::FluxQ8MatmulDp4aV1>(),
            )
        };
        guest_rc(
            trueos_vm::vmcall::OP_BP_VGPU_FLUX_Q8_MATMUL_DP4A_V1,
            device,
            0,
            payload,
        )
    } else {
        broker_flux_q8_matmul_dp4a_v1(direct_principal(), device, req)
    }
}

pub(crate) fn broker_flux_conv3x3_f16_v1(
    principal: Principal,
    device: u64,
    req: v::vgpu::FluxConv3x3F16V1,
) -> i32 {
    if req.reserved != 0 {
        return -22;
    }
    let (Ok(inp_offset), Ok(weights_offset), Ok(bias_offset), Ok(out_offset)) = (
        usize::try_from(req.inp_offset),
        usize::try_from(req.weights_offset),
        usize::try_from(req.bias_offset),
        usize::try_from(req.out_offset),
    ) else {
        return -22;
    };
    vgpu::call_flux_conv3x3_f16_v1(
        principal,
        DeviceHandle::from_raw(device),
        BufferHandle::from_raw(req.arena_buffer),
        inp_offset,
        weights_offset,
        bias_offset,
        out_offset,
        req.c_in,
        req.c_out,
        req.h,
        req.w,
        req.has_bias,
    )
    .map(|()| 0)
    .unwrap_or_else(|rc| rc)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn trueos_cabi_vgpu_flux_conv3x3_f16_v1(
    device: u64,
    req: *const v::vgpu::FluxConv3x3F16V1,
) -> i32 {
    if req.is_null() {
        return -14;
    }
    let req = unsafe { req.read() };
    if crate::hv::current_hull_guest_context_vm_id().is_some() {
        let payload = unsafe {
            core::slice::from_raw_parts(
                (&req as *const v::vgpu::FluxConv3x3F16V1).cast::<u8>(),
                core::mem::size_of::<v::vgpu::FluxConv3x3F16V1>(),
            )
        };
        guest_rc(
            trueos_vm::vmcall::OP_BP_VGPU_FLUX_CONV3X3_F16_V1,
            device,
            0,
            payload,
        )
    } else {
        broker_flux_conv3x3_f16_v1(direct_principal(), device, req)
    }
}

pub(crate) fn broker_flux_batch_submit_v1(
    principal: Principal,
    device: u64,
    req: v::vgpu::FluxBatchSubmitV1,
    descs: &[v::vgpu::FluxComputeDescV1],
) -> Result<u64, i32> {
    if req.flags != 0 || descs.is_empty() || descs.len() != req.desc_count as usize {
        return Err(-22);
    }
    vgpu::call_flux_batch_submit_v1(
        principal,
        DeviceHandle::from_raw(device),
        BufferHandle::from_raw(req.arena_buffer),
        descs,
        req.flags,
    )
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn trueos_cabi_vgpu_flux_batch_submit_v1(
    device: u64,
    req: *const v::vgpu::FluxBatchSubmitV1,
    descs: *const v::vgpu::FluxComputeDescV1,
    out_seq: *mut u64,
) -> i32 {
    if req.is_null() || descs.is_null() || out_seq.is_null() {
        return -14;
    }
    let req = unsafe { req.read() };
    let count = req.desc_count as usize;
    if count == 0 || count > v::vgpu::FLUX_BATCH_MAX_DESCS {
        return -22;
    }
    let descs_slice = unsafe { core::slice::from_raw_parts(descs, count) };
    let res = if crate::hv::current_hull_guest_context_vm_id().is_some() {
        let hdr_len = core::mem::size_of::<v::vgpu::FluxBatchSubmitV1>();
        let desc_bytes = count * core::mem::size_of::<v::vgpu::FluxComputeDescV1>();
        let mut buf = [0u8; core::mem::size_of::<v::vgpu::FluxBatchSubmitV1>()
            + v::vgpu::FLUX_BATCH_MAX_DESCS * core::mem::size_of::<v::vgpu::FluxComputeDescV1>()];
        unsafe {
            core::ptr::copy_nonoverlapping(
                (&req as *const v::vgpu::FluxBatchSubmitV1).cast::<u8>(),
                buf.as_mut_ptr(),
                hdr_len,
            );
            core::ptr::copy_nonoverlapping(
                descs.cast::<u8>(),
                buf.as_mut_ptr().add(hdr_len),
                desc_bytes,
            );
        }
        guest_handle(
            trueos_vm::vmcall::OP_BP_VGPU_FLUX_BATCH_SUBMIT_V1,
            device,
            0,
            &buf[..hdr_len + desc_bytes],
        )
    } else {
        broker_flux_batch_submit_v1(direct_principal(), device, req, descs_slice)
    };
    match res {
        Ok(seq) => {
            unsafe { out_seq.write(seq) };
            0
        }
        Err(rc) => rc,
    }
}

pub(crate) fn broker_flux_batch_poll_v1(
    principal: Principal,
    device: u64,
    req: v::vgpu::FluxBatchPollV1,
) -> Result<u32, i32> {
    if req.reserved != 0 {
        return Err(-22);
    }
    vgpu::call_flux_batch_poll_v1(
        principal,
        DeviceHandle::from_raw(device),
        req.seq,
        req.timeout_ms,
    )
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn trueos_cabi_vgpu_flux_batch_poll_v1(
    device: u64,
    req: *const v::vgpu::FluxBatchPollV1,
    out_status: *mut u32,
) -> i32 {
    if req.is_null() || out_status.is_null() {
        return -14;
    }
    let req = unsafe { req.read() };
    let res = if crate::hv::current_hull_guest_context_vm_id().is_some() {
        let payload = unsafe {
            core::slice::from_raw_parts(
                (&req as *const v::vgpu::FluxBatchPollV1).cast::<u8>(),
                core::mem::size_of::<v::vgpu::FluxBatchPollV1>(),
            )
        };
        let rc = guest_rc(
            trueos_vm::vmcall::OP_BP_VGPU_FLUX_BATCH_POLL_V1,
            device,
            0,
            payload,
        );
        if rc < 0 { Err(rc) } else { Ok(rc as u32) }
    } else {
        broker_flux_batch_poll_v1(direct_principal(), device, req)
    };
    match res {
        Ok(status) => {
            unsafe { out_status.write(status) };
            0
        }
        Err(rc) => rc,
    }
}

pub(crate) fn broker_open(principal: Principal, requested: u64) -> Result<u64, i32> {
    vgpu::open(principal, Capabilities::from_bits(requested))
        .map(DeviceHandle::raw)
        .map_err(|error| error.errno())
}

pub(crate) fn broker_close(principal: Principal, device: u64) -> i32 {
    vgpu::close(principal, DeviceHandle::from_raw(device))
        .map(|()| 0)
        .unwrap_or_else(|error| error.errno())
}

pub(crate) fn broker_device_info(
    principal: Principal,
    device: u64,
) -> Result<v::vgpu::DeviceInfo, i32> {
    vgpu::device_info(principal, DeviceHandle::from_raw(device))
        .map(|info| v::vgpu::DeviceInfo {
            capabilities: info.capabilities.bits(),
            epoch: info.epoch,
            memory_used: info.memory_used as u64,
            memory_quota: info.memory_quota as u64,
            buffer_count: info.buffer_count as u32,
            queue_count: info.queue_count as u32,
            flags: (if info.lost {
                v::vgpu::DeviceInfo::FLAG_LOST
            } else {
                0
            }) | (if info.adjacency_topology_rendering {
                v::vgpu::DeviceInfo::FLAG_ADJACENCY_TOPOLOGY_RENDERING
            } else {
                0
            }) | (if info.indexed_msaa4 {
                v::vgpu::DeviceInfo::FLAG_INDEXED_MSAA4
            } else {
                0
            }) | (if info.indexed_msaa2 {
                v::vgpu::DeviceInfo::FLAG_INDEXED_MSAA2
            } else {
                0
            }) | (if info.capabilities.contains(Capabilities::RENDER)
                && info.capabilities.contains(Capabilities::PRESENT)
            {
                v::vgpu::DeviceInfo::FLAG_INDEXED_STREAM_RESOURCES
            } else {
                0
            }) | (if info.emomodel_live_skin {
                v::vgpu::DeviceInfo::FLAG_EMOMODEL_LIVE_SKIN
                    | v::vgpu::DeviceInfo::FLAG_EMOMODEL_PACKED_SKIN
            } else {
                0
            }) | (if info.capabilities.contains(Capabilities::RENDER)
                && info.capabilities.contains(Capabilities::PRESENT)
                && crate::intel::voxy_headless_target_active()
            {
                v::vgpu::DeviceInfo::FLAG_COLORED_LINE_STREAM
            } else {
                0
            }),
            reserved: 0,
        })
        .map_err(|error| error.errno())
}

pub(crate) fn broker_device_diagnostics(
    principal: Principal,
    device: u64,
) -> Result<v::vgpu::DeviceDiagnostics, i32> {
    vgpu::device_diagnostics(principal, DeviceHandle::from_raw(device))
        .map(|diagnostics| v::vgpu::DeviceDiagnostics {
            copied_upload_bytes: diagnostics.copied_upload_bytes,
            flushed_vvideo_bytes: diagnostics.flushed_vvideo_bytes,
            mapping_digest: diagnostics.mapping_digest,
            vvideo_buffers: diagnostics.vvideo_buffers as u32,
            flags: if diagnostics.mapping_identity {
                v::vgpu::DeviceDiagnostics::FLAG_MAPPING_IDENTITY
            } else {
                0
            },
        })
        .map_err(|error| error.errno())
}

pub(crate) fn broker_buffer_create(
    principal: Principal,
    device: u64,
    bytes: usize,
    usage: u32,
) -> Result<u64, i32> {
    vgpu::create_buffer(principal, DeviceHandle::from_raw(device), bytes, usage)
        .map(BufferHandle::raw)
        .map_err(|error| error.errno())
}

pub(super) fn ui4_owner(principal: Principal) -> Result<crate::ui4::WindowOwner, i32> {
    match principal {
        Principal::HullGuest(vm_id) => u8::try_from(vm_id)
            .map(crate::ui4::WindowOwner::Vm)
            .map_err(|_| -13),
        _ => Err(-13),
    }
}

pub(crate) fn broker_ui4_surface_acquire(
    principal: Principal,
    device: u64,
    window_id: u32,
) -> Result<v::vgpu::SurfaceInfo, i32> {
    let owner = ui4_owner(principal)?;
    let descriptor = match crate::ui4::blueprint_ui4::begin_vgpu_surface_import(owner, window_id) {
        Ok(descriptor) => descriptor,
        Err(error) => {
            crate::log_rate_limited!(
                target: "vgpu";
                level: crate::log_os::LogLevel::Warn;
                first: 3;
                every: 1_000;
                "vgpu ui4 surface import rejected stage=descriptor owner={:?} window={} errno={} action=retry\n",
                owner,
                window_id,
                error,
            );
            return Err(error);
        }
    };
    let imported = match vgpu::import_ui4_surface(
        principal,
        DeviceHandle::from_raw(device),
        descriptor,
    ) {
        Ok(imported) => imported,
        Err(error) => {
            crate::log_rate_limited!(
                target: "vgpu";
                level: crate::log_os::LogLevel::Error;
                first: 3;
                every: 1_000;
                "vgpu ui4 surface import rejected stage=map error={} errno={} owner={:?} window={} device=0x{:X} phys=0x{:X} bytes=0x{:X} size={}x{} pitch={} action=abort-import-and-retry\n",
                error.name(),
                error.errno(),
                owner,
                window_id,
                device,
                descriptor.phys,
                descriptor.bytes,
                descriptor.width,
                descriptor.height,
                descriptor.pitch,
            );
            crate::ui4::blueprint_ui4::abort_vgpu_surface_import(owner, window_id);
            return Err(error.errno());
        }
    };
    if let Err(error) = crate::ui4::blueprint_ui4::commit_vgpu_surface_import(
        owner,
        window_id,
        imported.handle.raw(),
    ) {
        let _ =
            vgpu::discard_ui4_surface(principal, DeviceHandle::from_raw(device), imported.handle);
        crate::ui4::blueprint_ui4::abort_vgpu_surface_import(owner, window_id);
        return Err(error);
    }
    Ok(v::vgpu::SurfaceInfo {
        surface: imported.handle.raw(),
        bytes: imported.bytes as u64,
        width: imported.width,
        height: imported.height,
        pitch: imported.pitch,
        format: v::vgpu::SURFACE_FORMAT_RGBA8_UNORM_SRGB,
    })
}

pub(crate) fn broker_ui4_surface_discard(principal: Principal, device: u64, surface: u64) -> i32 {
    let owner = match ui4_owner(principal) {
        Ok(owner) => owner,
        Err(error) => return error,
    };
    let (window_id, released) = match vgpu::discard_ui4_surface(
        principal,
        DeviceHandle::from_raw(device),
        SurfaceHandle::from_raw(surface),
    ) {
        Ok(released) => released,
        Err(error) => return error.errno(),
    };
    crate::ui4::blueprint_ui4::complete_vgpu_surface_discard(
        owner,
        window_id,
        released.handle.raw(),
    )
    .map(|()| 0)
    .unwrap_or_else(|error| error)
}

pub(crate) fn broker_ui4_surface_clear_submit(
    principal: Principal,
    device: u64,
    queue: u64,
    surface: u64,
    rgba8_srgb: u32,
) -> Result<v::vgpu::TimelinePoint, i32> {
    let owner = ui4_owner(principal)?;
    let completed = vgpu::submit_ui4_surface_clear(
        principal,
        DeviceHandle::from_raw(device),
        QueueHandle::from_raw(queue),
        SurfaceHandle::from_raw(surface),
        rgba8_srgb,
    )
    .map_err(|error| error.errno())?;
    crate::ui4::blueprint_ui4::complete_vgpu_surface_submission(
        owner,
        completed.window_id,
        completed.surface.handle.raw(),
        completed.release,
    )?;
    Ok(v::vgpu::TimelinePoint {
        value: completed.point.value,
        physical_serial: completed.point.physical_serial,
    })
}

pub(crate) fn broker_shader_module_create(
    principal: Principal,
    device: u64,
    package_digest: u64,
) -> Result<u64, i32> {
    vgpu::create_shader_module(principal, DeviceHandle::from_raw(device), package_digest)
        .map(ShaderModuleHandle::raw)
        .map_err(|error| error.errno())
}

pub(crate) fn broker_shader_module_destroy(principal: Principal, device: u64, shader: u64) -> i32 {
    vgpu::destroy_shader_module(
        principal,
        DeviceHandle::from_raw(device),
        ShaderModuleHandle::from_raw(shader),
    )
    .map(|()| 0)
    .unwrap_or_else(|error| error.errno())
}

pub(crate) fn broker_render_pipeline_create(
    principal: Principal,
    device: u64,
    shader: u64,
    vertex_stride: u32,
    position_offset: u32,
) -> Result<u64, i32> {
    vgpu::create_render_pipeline(
        principal,
        DeviceHandle::from_raw(device),
        ShaderModuleHandle::from_raw(shader),
        vertex_stride,
        position_offset,
    )
    .map(RenderPipelineHandle::raw)
    .map_err(|error| error.errno())
}

pub(crate) fn broker_render_pipeline_destroy(
    principal: Principal,
    device: u64,
    pipeline: u64,
) -> i32 {
    vgpu::destroy_render_pipeline(
        principal,
        DeviceHandle::from_raw(device),
        RenderPipelineHandle::from_raw(pipeline),
    )
    .map(|()| 0)
    .unwrap_or_else(|error| error.errno())
}

fn broker_indexed_draw_topology(
    topology: u32,
) -> Result<crate::intel::render::ResidentScenePrimitiveTopology, i32> {
    use crate::intel::render::ResidentScenePrimitiveTopology as Topology;
    match topology {
        0 | v::vgpu::PRIMITIVE_TOPOLOGY_TRIANGLE_LIST => Ok(Topology::TriangleList),
        v::vgpu::PRIMITIVE_TOPOLOGY_LINE_LIST => Ok(Topology::LineList),
        v::vgpu::PRIMITIVE_TOPOLOGY_QUAD_LIST => Ok(Topology::QuadList),
        _ => Err(-22),
    }
}

#[cfg(test)]
mod indexed_draw_topology_tests {
    use super::broker_indexed_draw_topology;
    use crate::intel::render::ResidentScenePrimitiveTopology as Topology;

    #[test]
    fn legacy_zero_and_explicit_triangles_share_the_same_contract() {
        assert_eq!(broker_indexed_draw_topology(0), Ok(Topology::TriangleList));
        assert_eq!(broker_indexed_draw_topology(4), Ok(Topology::TriangleList));
    }

    #[test]
    fn line_and_quad_are_native_and_other_topologies_fail_closed() {
        assert_eq!(broker_indexed_draw_topology(2), Ok(Topology::LineList));
        assert_eq!(broker_indexed_draw_topology(7), Ok(Topology::QuadList));
        for value in [1, 3, 5, 6, 8, 9, 10, 11, 12, 15, 16, u32::MAX] {
            assert_eq!(broker_indexed_draw_topology(value), Err(-22));
        }
    }
}

fn decode_indexed_draw(draw: v::vgpu::IndexedDraw) -> Result<vgpu::Ui4IndexedDrawDescriptor, i32> {
    let topology = broker_indexed_draw_topology(draw.topology)?;
    if !v::vgpu::indexed_draw_flags_valid(draw.texture_reserved) {
        return Err(-22);
    }
    Ok(vgpu::Ui4IndexedDrawDescriptor {
        surface: SurfaceHandle::from_raw(draw.surface),
        pipeline: RenderPipelineHandle::from_raw(draw.pipeline),
        vertex_buffer: BufferHandle::from_raw(draw.vertex_buffer),
        index_buffer: BufferHandle::from_raw(draw.index_buffer),
        vertex_offset: usize::try_from(draw.vertex_offset).map_err(|_| -22)?,
        index_offset: usize::try_from(draw.index_offset).map_err(|_| -22)?,
        index_count: draw.index_count,
        first_index: draw.first_index,
        base_vertex: draw.base_vertex,
        clear_rgba8_srgb: draw.clear_rgba8_srgb,
        topology,
        sampled_texture: BufferHandle::from_raw(draw.sampled_texture),
        texture_width: draw.texture_width,
        texture_height: draw.texture_height,
        texture_pitch: draw.texture_pitch,
        sampler_flags: draw.sampler_flags,
        load_color: draw.texture_reserved & v::vgpu::INDEXED_DRAW_LOAD_COLOR != 0,
        retain_texture: draw.texture_reserved & v::vgpu::INDEXED_DRAW_LOAD_COLOR != 0,
        stream_resources: draw.texture_reserved & v::vgpu::INDEXED_DRAW_STREAM_RESOURCES != 0,
        sample_count: match draw.texture_reserved & v::vgpu::INDEXED_DRAW_MSAA_MASK {
            v::vgpu::INDEXED_DRAW_MSAA2 => 2,
            v::vgpu::INDEXED_DRAW_MSAA4 => 4,
            _ => 1,
        },
        depth_flags: draw.texture_reserved
            & !(v::vgpu::INDEXED_DRAW_LOAD_COLOR
                | v::vgpu::INDEXED_DRAW_MSAA_MASK
                | v::vgpu::INDEXED_DRAW_STREAM_RESOURCES),
    })
}

pub(crate) fn broker_ui4_indexed_submit(
    principal: Principal,
    device: u64,
    queue: u64,
    draw: v::vgpu::IndexedDraw,
) -> Result<v::vgpu::TimelinePoint, i32> {
    broker_ui4_indexed_submit_with_skin(principal, device, queue, draw, None)
}

pub(super) fn broker_ui4_indexed_submit_with_skin(
    principal: Principal,
    device: u64,
    queue: u64,
    draw: v::vgpu::IndexedDraw,
    live_skin: Option<vgpu::emomodel_live_skin::LiveSkinFrame<'_>>,
) -> Result<v::vgpu::TimelinePoint, i32> {
    let descriptor = decode_indexed_draw(draw)?;
    let owner = ui4_owner(principal)?;
    let completed = vgpu::submit_ui4_indexed_draw_with_skin(
        principal,
        DeviceHandle::from_raw(device),
        QueueHandle::from_raw(queue),
        descriptor,
        live_skin,
    )
    .map_err(|error| {
        crate::log_warn!(target: "vgpu";
            "vgpu indexed submission rejected error={} errno={} device=0x{:X} surface=0x{:X} texture={}x{} pitch={}\n",
            error.name(), error.errno(), device, draw.surface,
            draw.texture_width, draw.texture_height, draw.texture_pitch,
        );
        error.errno()
    })?;
    crate::ui4::blueprint_ui4::complete_vgpu_resident_surface_submission(
        owner,
        completed.window_id,
        completed.surface.handle.raw(),
        completed.release,
    )?;
    Ok(v::vgpu::TimelinePoint {
        value: completed.point.value,
        physical_serial: completed.point.physical_serial,
    })
}

pub(crate) fn broker_ui4_indexed_batch_submit(
    principal: Principal,
    device: u64,
    queue: u64,
    batch: v::vgpu::IndexedDrawBatch,
) -> Result<v::vgpu::TimelinePoint, i32> {
    let draw_count = usize::try_from(batch.draw_count).map_err(|_| -22)?;
    if draw_count == 0
        || draw_count > v::vgpu::MAX_INDEXED_BATCH_DRAWS
        || batch.draws[draw_count..]
            .iter()
            .any(|draw| *draw != v::vgpu::IndexedBatchDraw::default())
    {
        return Err(-22);
    }
    let owner = ui4_owner(principal)?;
    let draws = batch.draws[..draw_count]
        .iter()
        .map(|draw| vgpu::Ui4IndexedBatchDrawDescriptor {
            index_count: draw.index_count,
            first_index: draw.first_index,
            base_vertex: draw.base_vertex,
            rgba8_srgb: draw.rgba8_srgb,
            topology: crate::intel::render::ResidentScenePrimitiveTopology::TriangleList,
            point_width_px: 0,
            line_width_1px: false,
        })
        .collect();
    let completed = vgpu::submit_ui4_indexed_batch(
        principal,
        DeviceHandle::from_raw(device),
        QueueHandle::from_raw(queue),
        vgpu::Ui4IndexedBatchDescriptor {
            surface: SurfaceHandle::from_raw(batch.surface),
            pipeline: RenderPipelineHandle::from_raw(batch.pipeline),
            vertex_buffer: BufferHandle::from_raw(batch.vertex_buffer),
            index_buffer: BufferHandle::from_raw(batch.index_buffer),
            vertex_offset: usize::try_from(batch.vertex_offset).map_err(|_| -22)?,
            index_offset: usize::try_from(batch.index_offset).map_err(|_| -22)?,
            clear_rgba8_srgb: batch.clear_rgba8_srgb,
            load_color: false,
            draws,
        },
    )
    .map_err(|error| error.errno())?;
    crate::ui4::blueprint_ui4::complete_vgpu_resident_surface_submission(
        owner,
        completed.window_id,
        completed.surface.handle.raw(),
        completed.release,
    )?;
    Ok(v::vgpu::TimelinePoint {
        value: completed.point.value,
        physical_serial: completed.point.physical_serial,
    })
}

fn broker_primitive_topology(
    topology: u32,
) -> Result<crate::intel::render::ResidentScenePrimitiveTopology, i32> {
    match topology {
        v::vgpu::PRIMITIVE_TOPOLOGY_POINT_LIST => {
            Ok(crate::intel::render::ResidentScenePrimitiveTopology::PointList)
        }
        v::vgpu::PRIMITIVE_TOPOLOGY_LINE_LIST => {
            Ok(crate::intel::render::ResidentScenePrimitiveTopology::LineList)
        }
        v::vgpu::PRIMITIVE_TOPOLOGY_LINE_LIST_ADJ => {
            Ok(crate::intel::render::ResidentScenePrimitiveTopology::LineListAdj)
        }
        v::vgpu::PRIMITIVE_TOPOLOGY_LINE_LOOP => {
            Ok(crate::intel::render::ResidentScenePrimitiveTopology::LineLoop)
        }
        v::vgpu::PRIMITIVE_TOPOLOGY_LINE_STRIP => {
            Ok(crate::intel::render::ResidentScenePrimitiveTopology::LineStrip)
        }
        v::vgpu::PRIMITIVE_TOPOLOGY_LINE_STRIP_ADJ => {
            Ok(crate::intel::render::ResidentScenePrimitiveTopology::LineStripAdj)
        }
        v::vgpu::PRIMITIVE_TOPOLOGY_TRIANGLE_LIST => {
            Ok(crate::intel::render::ResidentScenePrimitiveTopology::TriangleList)
        }
        v::vgpu::PRIMITIVE_TOPOLOGY_TRIANGLE_LIST_ADJ => {
            Ok(crate::intel::render::ResidentScenePrimitiveTopology::TriangleListAdj)
        }
        v::vgpu::PRIMITIVE_TOPOLOGY_TRIANGLE_STRIP => {
            Ok(crate::intel::render::ResidentScenePrimitiveTopology::TriangleStrip)
        }
        v::vgpu::PRIMITIVE_TOPOLOGY_TRIANGLE_STRIP_ADJ => {
            Ok(crate::intel::render::ResidentScenePrimitiveTopology::TriangleStripAdj)
        }
        v::vgpu::PRIMITIVE_TOPOLOGY_TRIANGLE_FAN => {
            Ok(crate::intel::render::ResidentScenePrimitiveTopology::TriangleFan)
        }
        v::vgpu::PRIMITIVE_TOPOLOGY_QUAD_LIST => {
            Ok(crate::intel::render::ResidentScenePrimitiveTopology::QuadList)
        }
        v::vgpu::PRIMITIVE_TOPOLOGY_QUAD_STRIP => {
            Ok(crate::intel::render::ResidentScenePrimitiveTopology::QuadStrip)
        }
        v::vgpu::PRIMITIVE_TOPOLOGY_RECT_LIST => {
            Ok(crate::intel::render::ResidentScenePrimitiveTopology::RectList)
        }
        _ => Err(-95),
    }
}

#[cfg(test)]
mod primitive_topology_tests {
    use super::*;
    use crate::intel::render::ResidentScenePrimitiveTopology as Topology;

    #[test]
    fn v2_wire_values_reach_every_native_resident_topology() {
        let cases = [
            (v::vgpu::PRIMITIVE_TOPOLOGY_POINT_LIST, Topology::PointList),
            (v::vgpu::PRIMITIVE_TOPOLOGY_LINE_LIST, Topology::LineList),
            (v::vgpu::PRIMITIVE_TOPOLOGY_LINE_LIST_ADJ, Topology::LineListAdj),
            (v::vgpu::PRIMITIVE_TOPOLOGY_LINE_LOOP, Topology::LineLoop),
            (v::vgpu::PRIMITIVE_TOPOLOGY_LINE_STRIP, Topology::LineStrip),
            (v::vgpu::PRIMITIVE_TOPOLOGY_LINE_STRIP_ADJ, Topology::LineStripAdj),
            (v::vgpu::PRIMITIVE_TOPOLOGY_TRIANGLE_LIST, Topology::TriangleList),
            (v::vgpu::PRIMITIVE_TOPOLOGY_TRIANGLE_LIST_ADJ, Topology::TriangleListAdj),
            (v::vgpu::PRIMITIVE_TOPOLOGY_TRIANGLE_STRIP, Topology::TriangleStrip),
            (v::vgpu::PRIMITIVE_TOPOLOGY_TRIANGLE_STRIP_ADJ, Topology::TriangleStripAdj),
            (v::vgpu::PRIMITIVE_TOPOLOGY_TRIANGLE_FAN, Topology::TriangleFan),
            (v::vgpu::PRIMITIVE_TOPOLOGY_QUAD_LIST, Topology::QuadList),
            (v::vgpu::PRIMITIVE_TOPOLOGY_QUAD_STRIP, Topology::QuadStrip),
            (v::vgpu::PRIMITIVE_TOPOLOGY_RECT_LIST, Topology::RectList),
        ];

        for (wire, expected) in cases {
            assert_eq!(broker_primitive_topology(wire), Ok(expected));
        }
        assert_eq!(broker_primitive_topology(0), Err(-95));
        assert_eq!(broker_primitive_topology(u32::MAX), Err(-95));
    }
}

fn decode_indexed_batch_v2(
    batch: &v::vgpu::IndexedDrawBatchV2,
) -> Result<alloc::vec::Vec<vgpu::Ui4IndexedBatchDrawDescriptor>, i32> {
    use v::vgpu::{INDEXED_BATCH_V2_LINE_WIDTH_1PX, INDEXED_BATCH_V2_LOAD_COLOR};

    let draw_count = usize::try_from(batch.draw_count).map_err(|_| -22)?;
    if draw_count == 0
        || draw_count > v::vgpu::MAX_INDEXED_BATCH_V2_SUBMIT_DRAWS
        || batch.draws[..draw_count]
            .iter()
            .enumerate()
            .any(|(index, draw)| {
                let point_width = draw.reserved
                    & !(INDEXED_BATCH_V2_LOAD_COLOR | INDEXED_BATCH_V2_LINE_WIDTH_1PX);
                (index != 0 && draw.reserved & INDEXED_BATCH_V2_LOAD_COLOR != 0)
                    || point_width > v::vgpu::MAX_INDEXED_DRAW_POINT_WIDTH_PX
                    || (point_width != 0 && draw.topology != v::vgpu::PRIMITIVE_TOPOLOGY_POINT_LIST)
                    || (draw.reserved & INDEXED_BATCH_V2_LINE_WIDTH_1PX != 0
                        && draw.topology != v::vgpu::PRIMITIVE_TOPOLOGY_LINE_LIST)
            })
        || batch.draws[draw_count..]
            .iter()
            .any(|draw| *draw != v::vgpu::IndexedBatchDrawV2::default())
    {
        return Err(-22);
    }
    batch.draws[..draw_count]
        .iter()
        .map(|draw| {
            Ok(vgpu::Ui4IndexedBatchDrawDescriptor {
                index_count: draw.index_count,
                first_index: draw.first_index,
                base_vertex: draw.base_vertex,
                rgba8_srgb: draw.rgba8_srgb,
                topology: broker_primitive_topology(draw.topology)?,
                point_width_px: draw.reserved
                    & !(INDEXED_BATCH_V2_LOAD_COLOR | INDEXED_BATCH_V2_LINE_WIDTH_1PX),
                line_width_1px: draw.reserved & INDEXED_BATCH_V2_LINE_WIDTH_1PX != 0,
            })
        })
        .collect::<Result<_, i32>>()
}

#[cfg(test)]
mod indexed_batch_v2_tests {
    use super::*;

    fn batch() -> v::vgpu::IndexedDrawBatchV2 {
        let mut batch = v::vgpu::IndexedDrawBatchV2 {
            draw_count: 1,
            ..Default::default()
        };
        batch.draws[0] = v::vgpu::IndexedBatchDrawV2 {
            index_count: 4,
            topology: v::vgpu::PRIMITIVE_TOPOLOGY_LINE_LOOP,
            ..Default::default()
        };
        batch
    }

    #[test]
    fn line_loop_overlay_keeps_the_wire_layout_and_has_no_point_width() {
        assert_eq!(core::mem::size_of::<v::vgpu::IndexedBatchDrawV2>(), 24);
        assert_eq!(core::mem::size_of::<v::vgpu::IndexedDrawBatchV2>(), 14456);
        let mut batch = batch();
        assert_eq!(
            decode_indexed_batch_v2(&batch).unwrap()[0].point_width_px,
            0
        );
        batch.draws[0].reserved = v::vgpu::INDEXED_BATCH_V2_LOAD_COLOR;
        let draws = decode_indexed_batch_v2(&batch).unwrap();
        assert_eq!(
            draws[0].topology,
            crate::intel::render::ResidentScenePrimitiveTopology::LineLoop
        );
        assert_eq!(draws[0].point_width_px, 0);
    }

    #[test]
    fn load_flag_is_first_draw_only_and_does_not_enable_line_width_bits() {
        let mut batch = batch();
        batch.draws[0].reserved = v::vgpu::INDEXED_BATCH_V2_LOAD_COLOR | 3;
        assert!(decode_indexed_batch_v2(&batch).is_err());
        batch.draws[0].reserved = 0;
        batch.draw_count = 2;
        batch.draws[1] = batch.draws[0];
        batch.draws[1].reserved = v::vgpu::INDEXED_BATCH_V2_LOAD_COLOR;
        assert!(decode_indexed_batch_v2(&batch).is_err());
        batch.draw_count = 1;
        assert!(decode_indexed_batch_v2(&batch).is_err());
    }

    #[test]
    fn rejects_oversized_batches_before_resident_submission() {
        let mut batch = batch();
        let draw = batch.draws[0];
        batch.draws.fill(draw);
        batch.draw_count = v::vgpu::MAX_INDEXED_BATCH_V2_SUBMIT_DRAWS as u32;
        batch.draws[batch.draw_count as usize..].fill(Default::default());
        assert_eq!(decode_indexed_batch_v2(&batch).unwrap().len(), 340);
        batch.draws[340] = draw;
        batch.draw_count += 1;
        assert!(decode_indexed_batch_v2(&batch).is_err());
    }

    #[test]
    fn point_width_survives_overlay_and_unknown_bits_are_rejected() {
        let mut batch = batch();
        batch.draws[0].topology = v::vgpu::PRIMITIVE_TOPOLOGY_POINT_LIST;
        batch.draws[0].reserved = v::vgpu::INDEXED_BATCH_V2_LOAD_COLOR | 7;
        assert_eq!(
            decode_indexed_batch_v2(&batch).unwrap()[0].point_width_px,
            7
        );
        batch.draws[0].reserved |= 1 << 20;
        assert!(decode_indexed_batch_v2(&batch).is_err());
        batch.draw_count = 0;
        assert!(decode_indexed_batch_v2(&batch).is_err());
        batch.draw_count = v::vgpu::MAX_INDEXED_BATCH_V2_DRAWS as u32 + 1;
        assert!(decode_indexed_batch_v2(&batch).is_err());
    }

    #[test]
    fn one_pixel_width_is_opt_in_for_line_lists() {
        use v::vgpu::{INDEXED_BATCH_V2_LINE_WIDTH_1PX, INDEXED_BATCH_V2_LOAD_COLOR};

        let mut batch = batch();
        batch.draws[0].topology = v::vgpu::PRIMITIVE_TOPOLOGY_LINE_LIST;
        assert!(!decode_indexed_batch_v2(&batch).unwrap()[0].line_width_1px);
        batch.draws[0].reserved = INDEXED_BATCH_V2_LOAD_COLOR | INDEXED_BATCH_V2_LINE_WIDTH_1PX;
        let draws = decode_indexed_batch_v2(&batch).unwrap();
        assert!(draws[0].line_width_1px);
        assert_eq!(draws[0].point_width_px, 0);

        batch.draws[0].reserved |= 1;
        assert!(decode_indexed_batch_v2(&batch).is_err());
        batch.draws[0].reserved = INDEXED_BATCH_V2_LINE_WIDTH_1PX;
        for topology in [
            v::vgpu::PRIMITIVE_TOPOLOGY_POINT_LIST,
            v::vgpu::PRIMITIVE_TOPOLOGY_LINE_LOOP,
            v::vgpu::PRIMITIVE_TOPOLOGY_TRIANGLE_LIST,
        ] {
            batch.draws[0].topology = topology;
            assert!(decode_indexed_batch_v2(&batch).is_err());
        }
    }
}

pub(crate) fn broker_ui4_indexed_batch_submit_v2(
    principal: Principal,
    device: u64,
    queue: u64,
    batch: v::vgpu::IndexedDrawBatchV2,
) -> Result<v::vgpu::TimelinePoint, i32> {
    let owner = ui4_owner(principal)?;
    let draws = decode_indexed_batch_v2(&batch)?;
    let completed = vgpu::submit_ui4_indexed_batch(
        principal,
        DeviceHandle::from_raw(device),
        QueueHandle::from_raw(queue),
        vgpu::Ui4IndexedBatchDescriptor {
            surface: SurfaceHandle::from_raw(batch.surface),
            pipeline: RenderPipelineHandle::from_raw(batch.pipeline),
            vertex_buffer: BufferHandle::from_raw(batch.vertex_buffer),
            index_buffer: BufferHandle::from_raw(batch.index_buffer),
            vertex_offset: usize::try_from(batch.vertex_offset).map_err(|_| -22)?,
            index_offset: usize::try_from(batch.index_offset).map_err(|_| -22)?,
            clear_rgba8_srgb: batch.clear_rgba8_srgb,
            load_color: batch.draws[0].reserved & v::vgpu::INDEXED_BATCH_V2_LOAD_COLOR != 0,
            draws,
        },
    )
    .map_err(|error| error.errno())?;
    crate::ui4::blueprint_ui4::complete_vgpu_resident_surface_submission(
        owner,
        completed.window_id,
        completed.surface.handle.raw(),
        completed.release,
    )?;
    Ok(v::vgpu::TimelinePoint {
        value: completed.point.value,
        physical_serial: completed.point.physical_serial,
    })
}

pub(crate) fn broker_ui4_shingle_floor_submit_v1(
    principal: Principal,
    device: u64,
    queue: u64,
    request: v::vgpu::ShingleFloorSubmitRequestV1,
) -> Result<v::vgpu::TimelinePoint, i32> {
    let owner = ui4_owner(principal)?;
    let completed = vgpu::submit_ui4_shingle_floor_v1(
        principal,
        DeviceHandle::from_raw(device),
        QueueHandle::from_raw(queue),
        SurfaceHandle::from_raw(request.surface),
        BufferHandle::from_raw(request.slab_buffer),
        o1ui5::ShingleFloorSubmitV1 {
            shader_package_digest: request.shader_package_digest,
            slab_generation: request.slab_generation,
            reserved: request.reserved,
            slab_byte_offset: request.slab_byte_offset,
            slab_byte_length: request.slab_byte_length,
            active_count: request.active_count,
            capacity: request.capacity,
            push: o1ui5::FramePush {
                view_proj: request.view_proj,
                viewport: request.viewport,
                time_sec: request.time_sec,
                shingle_count: request.push_shingle_count,
            },
        },
    )
    .map_err(|error| error.errno())?;
    crate::ui4::blueprint_ui4::complete_vgpu_resident_surface_submission(
        owner,
        completed.window_id,
        completed.surface.handle.raw(),
        completed.release,
    )?;
    Ok(v::vgpu::TimelinePoint {
        value: completed.point.value,
        physical_serial: completed.point.physical_serial,
    })
}

pub(crate) fn broker_ui4_shingle_floor_submit_v2(
    principal: Principal,
    device: u64,
    queue: u64,
    request: v::vgpu::ShingleFloorSubmitRequestV2,
) -> Result<v::vgpu::TimelinePoint, i32> {
    let owner = ui4_owner(principal)?;
    let atlas_buffer = if request.atlas_buffer == 0 {
        None
    } else {
        Some(BufferHandle::from_raw(request.atlas_buffer))
    };
    let completed = vgpu::submit_ui4_shingle_floor_v2(
        principal,
        DeviceHandle::from_raw(device),
        QueueHandle::from_raw(queue),
        SurfaceHandle::from_raw(request.surface),
        BufferHandle::from_raw(request.slab_buffer),
        atlas_buffer,
        o1ui5::ShingleFloorSubmitV2 {
            shader_package_digest: request.shader_package_digest,
            slab_generation: request.slab_generation,
            reserved: request.reserved,
            slab_byte_offset: request.slab_byte_offset,
            slab_byte_length: request.slab_byte_length,
            active_count: request.active_count,
            capacity: request.capacity,
            atlas_byte_offset: request.atlas_byte_offset,
            atlas_byte_length: request.atlas_byte_length,
            push: o1ui5::FramePushV2 {
                view_proj: request.view_proj,
                viewport: request.viewport,
                time_sec: request.time_sec,
                shingle_count: request.push_shingle_count,
                atlas_page_width: request.atlas_page_width,
                atlas_page_height: request.atlas_page_height,
                atlas_page_count: request.atlas_page_count,
                atlas_flags: request.atlas_flags,
            },
        },
    )
    .map_err(|error| error.errno())?;
    crate::ui4::blueprint_ui4::complete_vgpu_resident_surface_submission(
        owner,
        completed.window_id,
        completed.surface.handle.raw(),
        completed.release,
    )?;
    Ok(v::vgpu::TimelinePoint {
        value: completed.point.value,
        physical_serial: completed.point.physical_serial,
    })
}

/// Private producer allocation, exact retirement, then tightly packed RGBA8
/// readback. The imported surface has no compositor window.
fn render_offscreen_rgba8(
    principal: Principal,
    device_handle: DeviceHandle,
    output: BufferHandle,
    [width, height]: [u32; 2],
    submit: impl FnOnce(SurfaceHandle) -> Result<vgpu::Ui4SurfaceIndexedCompletion, vgpu::VgpuError>,
) -> Result<v::vgpu::TimelinePoint, i32> {
    use crate::r::ui_surface;
    if width == 0 || height == 0 || width > 4096 || height > 4096 {
        return Err(-22);
    }
    let row_bytes = width as usize * 4;
    let bytes = row_bytes * height as usize;
    let info = vgpu::buffer_info(principal, device_handle, output).map_err(|e| e.errno())?;
    let usage = v::vgpu::BUFFER_USAGE_MAP_READ | v::vgpu::BUFFER_USAGE_MAP_WRITE;
    if info.bytes < bytes || info.usage & usage != usage || info.flags != 0 {
        return Err(-22);
    }
    let allocation = ui_surface::create_gpu_full_overwrite_surface(
        width,
        height,
        crate::graphics::primitives::UiSurfaceFormat::Rgba8888,
    )
    .map_err(|_| -12)?;
    let Some(access) = ui_surface::rgba_access(allocation) else {
        ui_surface::destroy_surface(allocation);
        return Err(-5);
    };
    let release_backing = || {
        // The vGPU import and the render target alias are separate mappings.
        // Keep this allocation live if the renderer cannot detach its alias.
        if !crate::intel::render::release_resident_scene_direct_ui4_target(
            access.phys,
            access.byte_len,
        ) {
            return Err(-5);
        }
        ui_surface::destroy_surface(allocation);
        Ok(())
    };
    let imported = match vgpu::import_ui4_surface(
        principal,
        device_handle,
        vgpu::Ui4SurfaceDescriptor {
            window_id: 0,
            phys: access.phys,
            producer_gpu: access.gpu,
            bytes: access.byte_len,
            width,
            height,
            pitch: access.pitch,
        },
    ) {
        Ok(surface) => surface,
        Err(error) => {
            ui_surface::destroy_surface(allocation);
            return Err(error.errno());
        }
    };
    let result = submit(imported.handle);
    let completed = match result {
        Ok(completed) => completed,
        Err(error) => {
            // Discard succeeds only before GPU admission or after a definitive
            // rollback. Uncertain retirement quarantines both mappings/backing.
            if vgpu::discard_ui4_surface(principal, device_handle, imported.handle).is_ok() {
                release_backing()?;
            }
            return Err(error.errno());
        }
    };
    // Both native draw paths validate the release and retire the import.
    crate::intel::dma_flush(access.virt, access.byte_len);
    let mut pixels = alloc::vec![0u8; bytes];
    for (row, destination) in pixels.chunks_exact_mut(row_bytes).enumerate() {
        unsafe {
            core::ptr::copy_nonoverlapping(
                access.virt.add(row * access.pitch as usize),
                destination.as_mut_ptr(),
                row_bytes,
            );
        }
    }
    release_backing()?;
    let copied = vgpu::write_buffer(principal, device_handle, output, 0, &pixels)
        // GPU work already retired: do not report a retryable pre-admission Busy.
        .map_err(|error| {
            if error.errno() == -16 {
                -5
            } else {
                error.errno()
            }
        })?;
    if copied != bytes {
        return Err(-5);
    }
    Ok(v::vgpu::TimelinePoint {
        value: completed.point.value,
        physical_serial: completed.point.physical_serial,
    })
}

pub(crate) fn broker_offscreen_indexed_batch_v1(
    principal: Principal,
    device: u64,
    queue: u64,
    request: v::vgpu::OffscreenIndexedBatchV1,
) -> Result<v::vgpu::TimelinePoint, i32> {
    let batch = request.batch;
    if batch.surface != 0 || batch.draws[0].reserved & v::vgpu::INDEXED_BATCH_V2_LOAD_COLOR != 0 {
        return Err(-22);
    }
    let draws = decode_indexed_batch_v2(&batch)?;
    let device = DeviceHandle::from_raw(device);
    render_offscreen_rgba8(
        principal,
        device,
        BufferHandle::from_raw(request.output_buffer),
        [request.width, request.height],
        |surface| {
            vgpu::submit_ui4_indexed_batch(
                principal,
                device,
                QueueHandle::from_raw(queue),
                vgpu::Ui4IndexedBatchDescriptor {
                    surface,
                    pipeline: RenderPipelineHandle::from_raw(batch.pipeline),
                    vertex_buffer: BufferHandle::from_raw(batch.vertex_buffer),
                    index_buffer: BufferHandle::from_raw(batch.index_buffer),
                    vertex_offset: batch.vertex_offset as usize,
                    index_offset: batch.index_offset as usize,
                    clear_rgba8_srgb: batch.clear_rgba8_srgb,
                    load_color: false,
                    draws,
                },
            )
        },
    )
}

pub(crate) fn broker_offscreen_indexed_draw_v1(
    principal: Principal,
    device: u64,
    queue: u64,
    request: v::vgpu::OffscreenIndexedDrawV1,
) -> Result<v::vgpu::TimelinePoint, i32> {
    let draw = request.draw;
    if draw.surface != 0
        || draw.topology != v::vgpu::PRIMITIVE_TOPOLOGY_TRIANGLE_LIST
        || draw.sampled_texture == 0
        || draw.texture_reserved != 0
        || crate::intel::render::drawable_depth_bytes(request.width, request.height).is_none()
    {
        return Err(-22);
    }
    let mut descriptor = decode_indexed_draw(draw)?;
    // Window ID zero is used only for private targets. Its device-owned D32
    // attachment keeps the shadow/readback pass out of the visible scene's
    // shared single-sample depth and Hi-Z storage.
    const GL_LEQUAL: u32 = 3;
    descriptor.depth_flags = v::vgpu::INDEXED_DRAW_DRAWABLE_DEPTH
        | v::vgpu::INDEXED_DRAW_DEPTH_TEST
        | v::vgpu::INDEXED_DRAW_DEPTH_WRITE
        | v::vgpu::INDEXED_DRAW_CLEAR_DEPTH
        | (GL_LEQUAL << v::vgpu::INDEXED_DRAW_DEPTH_COMPARE_SHIFT);
    let device = DeviceHandle::from_raw(device);
    render_offscreen_rgba8(
        principal,
        device,
        BufferHandle::from_raw(request.output_buffer),
        [request.width, request.height],
        |surface| {
            descriptor.surface = surface;
            vgpu::submit_ui4_indexed_draw(
                principal, device, QueueHandle::from_raw(queue), descriptor,
            )
        },
    )
}

pub(crate) fn broker_ui4_prepared_raster_batch_v1(
    principal: Principal,
    device: u64,
    queue: u64,
    batch: v::vgpu::PreparedRasterBatchV1,
) -> Result<v::vgpu::TimelinePoint, i32> {
    let owner = ui4_owner(principal)?;
    let completed = vgpu::submit_ui4_prepared_raster_batch_v1(
        principal,
        DeviceHandle::from_raw(device),
        QueueHandle::from_raw(queue),
        batch,
    )
    .map_err(|error| error.errno())?;
    crate::ui4::blueprint_ui4::complete_vgpu_resident_surface_submission(
        owner,
        completed.window_id,
        completed.surface.handle.raw(),
        completed.release,
    )?;
    Ok(v::vgpu::TimelinePoint {
        value: completed.point.value,
        physical_serial: completed.point.physical_serial,
    })
}

pub(crate) fn broker_retained_mesh_create(
    principal: Principal,
    device: u64,
    descriptor: v::vgpu::RetainedMeshDescriptor,
) -> Result<u64, i32> {
    vgpu::create_retained_mesh(principal, DeviceHandle::from_raw(device), descriptor)
        .map(vgpu::RetainedMeshHandle::raw)
        .map_err(|error| error.errno())
}

pub(crate) fn broker_retained_mesh_destroy(principal: Principal, device: u64, mesh: u64) -> i32 {
    vgpu::destroy_retained_mesh(
        principal,
        DeviceHandle::from_raw(device),
        vgpu::RetainedMeshHandle::from_raw(mesh),
    )
    .map(|()| 0)
    .unwrap_or_else(|error| error.errno())
}

pub(crate) fn broker_retained_frame_submit(
    principal: Principal,
    device: u64,
    queue: u64,
    submit: v::vgpu::RetainedFrameSubmit,
) -> Result<v::vgpu::TimelinePoint, i32> {
    broker_retained_frame_submit_inner(principal, device, queue, submit, None, None, None)
}

pub(crate) fn broker_retained_frame_submit_v2(
    principal: Principal,
    device: u64,
    queue: u64,
    submit: v::vgpu::RetainedFrameSubmitV2,
) -> Result<v::vgpu::TimelinePoint, i32> {
    broker_retained_frame_submit_inner(
        principal,
        device,
        queue,
        submit.frame,
        Some(submit.material_parameters),
        None,
        None,
    )
}

pub(crate) fn broker_retained_frame_submit_v3(
    principal: Principal,
    device: u64,
    queue: u64,
    submit: v::vgpu::RetainedFrameSubmitV3,
) -> Result<v::vgpu::TimelinePoint, i32> {
    broker_retained_frame_submit_inner(
        principal,
        device,
        queue,
        submit.frame.frame,
        Some(submit.frame.material_parameters),
        Some(submit),
        None,
    )
}
pub(crate) fn broker_retained_frame_submit_v4(
    principal: Principal,
    device: u64,
    queue: u64,
    submit: v::vgpu::RetainedFrameSubmitV4,
) -> Result<v::vgpu::TimelinePoint, i32> {
    broker_retained_frame_submit_inner(
        principal,
        device,
        queue,
        submit.frame.frame,
        Some(submit.frame.material_parameters),
        None,
        Some(submit.cubes),
    )
}
fn broker_retained_frame_submit_inner(
    principal: Principal,
    device: u64,
    queue: u64,
    submit: v::vgpu::RetainedFrameSubmit,
    material_parameters: Option<v::vgpu::RetainedMaterialParameters>,
    scene: Option<v::vgpu::RetainedFrameSubmitV3>,
    cubes: Option<v::vgpu::RetainedCubeDraw>,
) -> Result<v::vgpu::TimelinePoint, i32> {
    let owner = ui4_owner(principal)?;
    let completed = vgpu::submit_ui4_retained_frame(
        principal,
        owner,
        DeviceHandle::from_raw(device),
        QueueHandle::from_raw(queue),
        submit,
        material_parameters,
        scene,
        cubes,
        None,
    )
    .map_err(|error| error.errno())?;
    complete_retained_frame(owner, completed)
}

fn complete_retained_frame(
    owner: crate::ui4::WindowOwner,
    completed: vgpu::Ui4SurfaceRetainedCompletion,
) -> Result<v::vgpu::TimelinePoint, i32> {
    use crate::ui4::{FrameGpuRelease, blueprint_ui4};

    let window = completed.window_id;
    let surface = completed.surface.handle.raw();
    match completed.release {
        FrameGpuRelease::ResidentScene(release) => {
            blueprint_ui4::complete_vgpu_resident_surface_submission(owner, window, surface, release)?;
        }
        FrameGpuRelease::Compute(release) => {
            blueprint_ui4::complete_vgpu_surface_submission(owner, window, surface, release)?;
        }
    }
    Ok(v::vgpu::TimelinePoint {
        value: completed.point.value,
        physical_serial: completed.point.physical_serial,
    })
}

pub(crate) fn broker_buffer_destroy(principal: Principal, device: u64, buffer: u64) -> i32 {
    vgpu::destroy_buffer(principal, DeviceHandle::from_raw(device), BufferHandle::from_raw(buffer))
        .map(|()| 0)
        .unwrap_or_else(|error| error.errno())
}

pub(crate) fn broker_buffer_write(
    principal: Principal,
    device: u64,
    buffer: u64,
    offset: usize,
    bytes: &[u8],
) -> Result<usize, i32> {
    vgpu::write_buffer(
        principal,
        DeviceHandle::from_raw(device),
        BufferHandle::from_raw(buffer),
        offset,
        bytes,
    )
    .map_err(|error| error.errno())
}

pub(crate) fn broker_buffer_read(
    principal: Principal,
    device: u64,
    buffer: u64,
    offset: usize,
    out: &mut [u8],
) -> Result<usize, i32> {
    vgpu::read_buffer(
        principal,
        DeviceHandle::from_raw(device),
        BufferHandle::from_raw(buffer),
        offset,
        out,
    )
    .map_err(|error| error.errno())
}

pub(crate) fn broker_buffer_info(
    principal: Principal,
    device: u64,
    buffer: u64,
) -> Result<v::vgpu::BufferInfo, i32> {
    vgpu::buffer_info(principal, DeviceHandle::from_raw(device), BufferHandle::from_raw(buffer))
        .map(|info| v::vgpu::BufferInfo {
            bytes: info.bytes as u64,
            usage: info.usage,
            flags: info.flags,
        })
        .map_err(|error| error.errno())
}

pub(crate) fn broker_vvideo_create(
    principal: Principal,
    device: u64,
    guest_va: u64,
    bytes: usize,
    usage: u32,
) -> Result<u64, i32> {
    vgpu::create_vvideo_mem(principal, DeviceHandle::from_raw(device), guest_va, bytes, usage)
        .map(BufferHandle::raw)
        .map_err(|error| error.errno())
}

pub(crate) fn broker_vvideo_flush(
    principal: Principal,
    device: u64,
    buffer: u64,
    offset: usize,
    bytes: usize,
) -> i32 {
    vgpu::flush_vvideo_mem(
        principal,
        DeviceHandle::from_raw(device),
        BufferHandle::from_raw(buffer),
        offset,
        bytes,
    )
    .map(|_| 0)
    .unwrap_or_else(|error| error.errno())
}

pub(crate) fn broker_vvideo_invalidate(
    principal: Principal,
    device: u64,
    buffer: u64,
    offset: usize,
    bytes: usize,
) -> i32 {
    vgpu::invalidate_vvideo_mem(
        principal,
        DeviceHandle::from_raw(device),
        BufferHandle::from_raw(buffer),
        offset,
        bytes,
    )
    .map(|_| 0)
    .unwrap_or_else(|error| error.errno())
}

pub(crate) fn broker_queue_create(
    principal: Principal,
    device: u64,
    class: u32,
) -> Result<u64, i32> {
    let class = queue_class(class)?;
    vgpu::create_queue(principal, DeviceHandle::from_raw(device), class)
        .map(QueueHandle::raw)
        .map_err(|error| error.errno())
}

pub(crate) fn broker_queue_destroy(principal: Principal, device: u64, queue: u64) -> i32 {
    vgpu::destroy_queue(principal, DeviceHandle::from_raw(device), QueueHandle::from_raw(queue))
        .map(|()| 0)
        .unwrap_or_else(|error| error.errno())
}

pub(crate) fn broker_submit_control_nop(
    principal: Principal,
    device: u64,
    queue: u64,
) -> Result<v::vgpu::TimelinePoint, i32> {
    vgpu::submit_control_nop(
        principal,
        DeviceHandle::from_raw(device),
        QueueHandle::from_raw(queue),
    )
    .map(|point| v::vgpu::TimelinePoint {
        value: point.value,
        physical_serial: point.physical_serial,
    })
    .map_err(|error| error.errno())
}

pub(crate) fn broker_timeline(
    principal: Principal,
    device: u64,
    queue: u64,
) -> Result<v::vgpu::TimelineStatus, i32> {
    vgpu::timeline_status(principal, DeviceHandle::from_raw(device), QueueHandle::from_raw(queue))
        .map(|status| v::vgpu::TimelineStatus {
            submitted: status.submitted,
            completed: status.completed,
            failures: status.failures,
            last_physical_serial: status.last_physical_serial,
        })
        .map_err(|error| error.errno())
}

pub(crate) fn broker_wait(principal: Principal, device: u64, queue: u64, value: u64) -> i32 {
    vgpu::wait_timeline(
        principal,
        DeviceHandle::from_raw(device),
        QueueHandle::from_raw(queue),
        value,
    )
    .map(|()| 0)
    .unwrap_or_else(|error| error.errno())
}

pub(super) fn guest_rc(op: u32, arg0: u64, arg1: u64, request: &[u8]) -> i32 {
    let (status, data) = trueos_vm::vmcall::call_with_payload(op, arg0, arg1, request, &mut []);
    if status == trueos_vm::vmcall::STATUS_OK {
        data as i64 as i32
    } else {
        -5
    }
}

fn guest_handle(op: u32, arg0: u64, arg1: u64, request: &[u8]) -> Result<u64, i32> {
    let (status, data) = trueos_vm::vmcall::call_with_payload(op, arg0, arg1, request, &mut []);
    if status != trueos_vm::vmcall::STATUS_OK {
        return Err(-5);
    }
    if (data as i64) < 0 {
        Err(data as i64 as i32)
    } else {
        Ok(data)
    }
}

pub(super) fn guest_record<T: Copy + Default>(
    op: u32,
    arg0: u64,
    arg1: u64,
    request: &[u8],
) -> Result<T, i32> {
    let mut value = T::default();
    let out = unsafe {
        core::slice::from_raw_parts_mut(
            (&mut value as *mut T).cast::<u8>(),
            core::mem::size_of::<T>(),
        )
    };
    let (status, rc) = trueos_vm::vmcall::call_with_payload(op, arg0, arg1, request, out);
    if status != trueos_vm::vmcall::STATUS_OK {
        return Err(-5);
    }
    if (rc as i64) < 0 {
        Err(rc as i64 as i32)
    } else {
        Ok(value)
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn trueos_cabi_vgpu_open(requested_caps: u64, out_device: *mut u64) -> i32 {
    if out_device.is_null() {
        return -14;
    }
    let result = if crate::hv::current_hull_guest_context_vm_id().is_some() {
        guest_handle(trueos_vm::vmcall::OP_BP_VGPU_OPEN, requested_caps, 0, &[])
    } else {
        broker_open(direct_principal(), requested_caps)
    };
    match result {
        Ok(handle) => {
            unsafe { out_device.write(handle) };
            0
        }
        Err(rc) => rc,
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn trueos_cabi_vgpu_close(device: u64) -> i32 {
    if crate::hv::current_hull_guest_context_vm_id().is_some() {
        guest_rc(trueos_vm::vmcall::OP_BP_VGPU_CLOSE, device, 0, &[])
    } else {
        broker_close(direct_principal(), device)
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn trueos_cabi_vgpu_device_info(
    device: u64,
    out_info: *mut v::vgpu::DeviceInfo,
) -> i32 {
    if out_info.is_null() {
        return -14;
    }
    let result = if crate::hv::current_hull_guest_context_vm_id().is_some() {
        guest_record(trueos_vm::vmcall::OP_BP_VGPU_DEVICE_INFO, device, 0, &[])
    } else {
        broker_device_info(direct_principal(), device)
    };
    match result {
        Ok(info) => {
            unsafe { out_info.write(info) };
            0
        }
        Err(rc) => rc,
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn trueos_cabi_vgpu_device_diagnostics(
    device: u64,
    out: *mut v::vgpu::DeviceDiagnostics,
) -> i32 {
    if out.is_null() {
        return -14;
    }
    let result = if crate::hv::current_hull_guest_context_vm_id().is_some() {
        guest_record(trueos_vm::vmcall::OP_BP_VGPU_DEVICE_DIAGNOSTICS, device, 0, &[])
    } else {
        broker_device_diagnostics(direct_principal(), device)
    };
    match result {
        Ok(diagnostics) => {
            unsafe { out.write(diagnostics) };
            0
        }
        Err(rc) => rc,
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn trueos_cabi_vgpu_buffer_create(
    device: u64,
    bytes: usize,
    usage: u32,
    out_buffer: *mut u64,
) -> i32 {
    if out_buffer.is_null() {
        return -14;
    }
    let result = if crate::hv::current_hull_guest_context_vm_id().is_some() {
        guest_handle(
            trueos_vm::vmcall::OP_BP_VGPU_BUFFER_CREATE,
            device,
            bytes as u64,
            &usage.to_le_bytes(),
        )
    } else {
        broker_buffer_create(direct_principal(), device, bytes, usage)
    };
    match result {
        Ok(handle) => {
            unsafe { out_buffer.write(handle) };
            0
        }
        Err(rc) => rc,
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn trueos_cabi_vgpu_ui4_surface_acquire(
    device: u64,
    window_id: u32,
    out: *mut v::vgpu::SurfaceInfo,
) -> i32 {
    if out.is_null() {
        return -14;
    }
    let result = if crate::hv::current_hull_guest_context_vm_id().is_some() {
        guest_record(
            trueos_vm::vmcall::OP_BP_VGPU_UI4_SURFACE_ACQUIRE,
            device,
            window_id as u64,
            &[],
        )
    } else {
        broker_ui4_surface_acquire(direct_principal(), device, window_id)
    };
    match result {
        Ok(info) => {
            unsafe { out.write(info) };
            0
        }
        Err(rc) => rc,
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn trueos_cabi_vgpu_ui4_surface_discard(device: u64, surface: u64) -> i32 {
    if crate::hv::current_hull_guest_context_vm_id().is_some() {
        guest_rc(trueos_vm::vmcall::OP_BP_VGPU_UI4_SURFACE_DISCARD, device, surface, &[])
    } else {
        broker_ui4_surface_discard(direct_principal(), device, surface)
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn trueos_cabi_vgpu_ui4_surface_clear_submit(
    device: u64,
    queue: u64,
    surface: u64,
    rgba8_srgb: u32,
    out_point: *mut v::vgpu::TimelinePoint,
) -> i32 {
    if out_point.is_null() {
        return -14;
    }
    let mut payload = [0u8; 12];
    payload[..8].copy_from_slice(&surface.to_le_bytes());
    payload[8..].copy_from_slice(&rgba8_srgb.to_le_bytes());
    let result = if crate::hv::current_hull_guest_context_vm_id().is_some() {
        guest_record(
            trueos_vm::vmcall::OP_BP_VGPU_UI4_SURFACE_CLEAR_SUBMIT,
            device,
            queue,
            &payload,
        )
    } else {
        broker_ui4_surface_clear_submit(direct_principal(), device, queue, surface, rgba8_srgb)
    };
    match result {
        Ok(point) => {
            unsafe { out_point.write(point) };
            0
        }
        Err(rc) => rc,
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn trueos_cabi_vgpu_shader_module_create(
    device: u64,
    package_digest: u64,
    out_shader: *mut u64,
) -> i32 {
    if out_shader.is_null() {
        return -14;
    }
    let result = if crate::hv::current_hull_guest_context_vm_id().is_some() {
        guest_handle(
            trueos_vm::vmcall::OP_BP_VGPU_SHADER_MODULE_CREATE,
            device,
            package_digest,
            &[],
        )
    } else {
        broker_shader_module_create(direct_principal(), device, package_digest)
    };
    match result {
        Ok(handle) => {
            unsafe { out_shader.write(handle) };
            0
        }
        Err(rc) => rc,
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn trueos_cabi_vgpu_shader_module_destroy(device: u64, shader: u64) -> i32 {
    if crate::hv::current_hull_guest_context_vm_id().is_some() {
        guest_rc(trueos_vm::vmcall::OP_BP_VGPU_SHADER_MODULE_DESTROY, device, shader, &[])
    } else {
        broker_shader_module_destroy(direct_principal(), device, shader)
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn trueos_cabi_vgpu_render_pipeline_create(
    device: u64,
    shader: u64,
    vertex_stride: u32,
    position_offset: u32,
    out_pipeline: *mut u64,
) -> i32 {
    if out_pipeline.is_null() {
        return -14;
    }
    let mut payload = [0u8; 8];
    payload[..4].copy_from_slice(&vertex_stride.to_le_bytes());
    payload[4..].copy_from_slice(&position_offset.to_le_bytes());
    let result = if crate::hv::current_hull_guest_context_vm_id().is_some() {
        guest_handle(trueos_vm::vmcall::OP_BP_VGPU_RENDER_PIPELINE_CREATE, device, shader, &payload)
    } else {
        broker_render_pipeline_create(
            direct_principal(),
            device,
            shader,
            vertex_stride,
            position_offset,
        )
    };
    match result {
        Ok(handle) => {
            unsafe { out_pipeline.write(handle) };
            0
        }
        Err(rc) => rc,
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn trueos_cabi_vgpu_render_pipeline_destroy(device: u64, pipeline: u64) -> i32 {
    if crate::hv::current_hull_guest_context_vm_id().is_some() {
        guest_rc(trueos_vm::vmcall::OP_BP_VGPU_RENDER_PIPELINE_DESTROY, device, pipeline, &[])
    } else {
        broker_render_pipeline_destroy(direct_principal(), device, pipeline)
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn trueos_cabi_vgpu_ui4_indexed_submit(
    device: u64,
    queue: u64,
    draw: *const v::vgpu::IndexedDraw,
    out_point: *mut v::vgpu::TimelinePoint,
) -> i32 {
    if draw.is_null() || out_point.is_null() {
        return -14;
    }
    let draw = unsafe { draw.read() };
    let payload = unsafe {
        core::slice::from_raw_parts(
            (&draw as *const v::vgpu::IndexedDraw).cast::<u8>(),
            core::mem::size_of::<v::vgpu::IndexedDraw>(),
        )
    };
    let result = if crate::hv::current_hull_guest_context_vm_id().is_some() {
        guest_record(trueos_vm::vmcall::OP_BP_VGPU_UI4_INDEXED_SUBMIT, device, queue, payload)
    } else {
        broker_ui4_indexed_submit(direct_principal(), device, queue, draw)
    };
    match result {
        Ok(point) => {
            unsafe { out_point.write(point) };
            0
        }
        Err(rc) => rc,
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn trueos_cabi_vgpu_ui4_indexed_batch_submit(
    device: u64,
    queue: u64,
    batch: *const v::vgpu::IndexedDrawBatch,
    out_point: *mut v::vgpu::TimelinePoint,
) -> i32 {
    if batch.is_null() || out_point.is_null() {
        return -14;
    }
    let batch = unsafe { batch.read() };
    let payload = unsafe {
        core::slice::from_raw_parts(
            (&batch as *const v::vgpu::IndexedDrawBatch).cast::<u8>(),
            core::mem::size_of::<v::vgpu::IndexedDrawBatch>(),
        )
    };
    let result = if crate::hv::current_hull_guest_context_vm_id().is_some() {
        guest_record(trueos_vm::vmcall::OP_BP_VGPU_UI4_INDEXED_BATCH_SUBMIT, device, queue, payload)
    } else {
        broker_ui4_indexed_batch_submit(direct_principal(), device, queue, batch)
    };
    match result {
        Ok(point) => {
            unsafe { out_point.write(point) };
            0
        }
        Err(rc) => rc,
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn trueos_cabi_vgpu_offscreen_indexed_draw_v1(
    device: u64,
    queue: u64,
    request: *const v::vgpu::OffscreenIndexedDrawV1,
    out_point: *mut v::vgpu::TimelinePoint,
) -> i32 {
    if request.is_null() || out_point.is_null() {
        return -14;
    }
    let request = unsafe { request.read() };
    let result = if crate::hv::current_hull_guest_context_vm_id().is_some() {
        let payload = unsafe {
            core::slice::from_raw_parts(
                (&request as *const v::vgpu::OffscreenIndexedDrawV1).cast::<u8>(),
                core::mem::size_of::<v::vgpu::OffscreenIndexedDrawV1>(),
            )
        };
        guest_record(
            trueos_vm::vmcall::OP_BP_VGPU_OFFSCREEN_INDEXED_DRAW_V1,
            device,
            queue,
            payload,
        )
    } else {
        broker_offscreen_indexed_draw_v1(direct_principal(), device, queue, request)
    };
    match result {
        Ok(point) => {
            unsafe { out_point.write(point) };
            0
        }
        Err(rc) => rc,
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn trueos_cabi_vgpu_offscreen_indexed_batch_v1(
    device: u64,
    queue: u64,
    batch: *const v::vgpu::OffscreenIndexedBatchV1,
    out_point: *mut v::vgpu::TimelinePoint,
) -> i32 {
    if batch.is_null() || out_point.is_null() {
        return -14;
    }
    let batch = unsafe { batch.read() };
    let payload = unsafe {
        core::slice::from_raw_parts(
            (&batch as *const v::vgpu::OffscreenIndexedBatchV1).cast::<u8>(),
            core::mem::size_of::<v::vgpu::OffscreenIndexedBatchV1>(),
        )
    };
    let result = if crate::hv::current_hull_guest_context_vm_id().is_some() {
        guest_record(
            trueos_vm::vmcall::OP_BP_VGPU_OFFSCREEN_INDEXED_BATCH_V1,
            device,
            queue,
            payload,
        )
    } else {
        broker_offscreen_indexed_batch_v1(direct_principal(), device, queue, batch)
    };
    match result {
        Ok(point) => {
            unsafe { out_point.write(point) };
            0
        }
        Err(rc) => rc,
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn trueos_cabi_vgpu_ui4_indexed_batch_submit_v2(
    device: u64,
    queue: u64,
    batch: *const v::vgpu::IndexedDrawBatchV2,
    out_point: *mut v::vgpu::TimelinePoint,
) -> i32 {
    if batch.is_null() || out_point.is_null() {
        return -14;
    }
    let batch = unsafe { batch.read() };
    let payload = unsafe {
        core::slice::from_raw_parts(
            (&batch as *const v::vgpu::IndexedDrawBatchV2).cast::<u8>(),
            core::mem::size_of::<v::vgpu::IndexedDrawBatchV2>(),
        )
    };
    let result = if crate::hv::current_hull_guest_context_vm_id().is_some() {
        guest_record(
            trueos_vm::vmcall::OP_BP_VGPU_UI4_INDEXED_BATCH_SUBMIT_V2,
            device,
            queue,
            payload,
        )
    } else {
        broker_ui4_indexed_batch_submit_v2(direct_principal(), device, queue, batch)
    };
    match result {
        Ok(point) => {
            unsafe { out_point.write(point) };
            0
        }
        Err(rc) => rc,
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn trueos_cabi_vgpu_ui4_shingle_floor_submit_v1(
    device: u64,
    queue: u64,
    request: *const v::vgpu::ShingleFloorSubmitRequestV1,
    out_point: *mut v::vgpu::TimelinePoint,
) -> i32 {
    if request.is_null() || out_point.is_null() {
        return -14;
    }
    let request = unsafe { request.read() };
    let payload = unsafe {
        core::slice::from_raw_parts(
            (&request as *const v::vgpu::ShingleFloorSubmitRequestV1).cast::<u8>(),
            core::mem::size_of::<v::vgpu::ShingleFloorSubmitRequestV1>(),
        )
    };
    let result = if crate::hv::current_hull_guest_context_vm_id().is_some() {
        guest_record(
            trueos_vm::vmcall::OP_BP_VGPU_UI4_SHINGLE_FLOOR_SUBMIT_V1,
            device,
            queue,
            payload,
        )
    } else {
        broker_ui4_shingle_floor_submit_v1(direct_principal(), device, queue, request)
    };
    match result {
        Ok(point) => {
            unsafe { out_point.write(point) };
            0
        }
        Err(rc) => rc,
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn trueos_cabi_vgpu_ui4_shingle_floor_submit_v2(
    device: u64,
    queue: u64,
    request: *const v::vgpu::ShingleFloorSubmitRequestV2,
    out_point: *mut v::vgpu::TimelinePoint,
) -> i32 {
    if request.is_null() || out_point.is_null() {
        return -14;
    }
    let request = unsafe { request.read() };
    let payload = unsafe {
        core::slice::from_raw_parts(
            (&request as *const v::vgpu::ShingleFloorSubmitRequestV2).cast::<u8>(),
            core::mem::size_of::<v::vgpu::ShingleFloorSubmitRequestV2>(),
        )
    };
    let result = if crate::hv::current_hull_guest_context_vm_id().is_some() {
        guest_record(
            trueos_vm::vmcall::OP_BP_VGPU_UI4_SHINGLE_FLOOR_SUBMIT_V2,
            device,
            queue,
            payload,
        )
    } else {
        broker_ui4_shingle_floor_submit_v2(direct_principal(), device, queue, request)
    };
    match result {
        Ok(point) => {
            unsafe { out_point.write(point) };
            0
        }
        Err(rc) => rc,
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn trueos_cabi_vgpu_ui4_prepared_raster_batch_v1(
    device: u64,
    queue: u64,
    batch: *const v::vgpu::PreparedRasterBatchV1,
    out_point: *mut v::vgpu::TimelinePoint,
) -> i32 {
    if batch.is_null() || out_point.is_null() {
        return -14;
    }
    let batch = unsafe { batch.read() };
    let payload = unsafe {
        core::slice::from_raw_parts(
            (&batch as *const v::vgpu::PreparedRasterBatchV1).cast::<u8>(),
            core::mem::size_of::<v::vgpu::PreparedRasterBatchV1>(),
        )
    };
    let result = if crate::hv::current_hull_guest_context_vm_id().is_some() {
        guest_record(
            trueos_vm::vmcall::OP_BP_VGPU_UI4_PREPARED_RASTER_BATCH_V1,
            device,
            queue,
            payload,
        )
    } else {
        broker_ui4_prepared_raster_batch_v1(direct_principal(), device, queue, batch)
    };
    match result {
        Ok(point) => {
            unsafe { out_point.write(point) };
            0
        }
        Err(rc) => rc,
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn trueos_cabi_vgpu_retained_mesh_create(
    device: u64,
    descriptor: *const v::vgpu::RetainedMeshDescriptor,
    out_mesh: *mut u64,
) -> i32 {
    if descriptor.is_null() || out_mesh.is_null() {
        return -14;
    }
    let descriptor = unsafe { descriptor.read() };
    let payload = unsafe {
        core::slice::from_raw_parts(
            (&descriptor as *const v::vgpu::RetainedMeshDescriptor).cast::<u8>(),
            core::mem::size_of::<v::vgpu::RetainedMeshDescriptor>(),
        )
    };
    let result = if crate::hv::current_hull_guest_context_vm_id().is_some() {
        guest_handle(trueos_vm::vmcall::OP_BP_VGPU_RETAINED_MESH_CREATE, device, 0, payload)
    } else {
        broker_retained_mesh_create(direct_principal(), device, descriptor)
    };
    match result {
        Ok(mesh) => {
            unsafe { out_mesh.write(mesh) };
            0
        }
        Err(rc) => rc,
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn trueos_cabi_vgpu_retained_mesh_destroy(device: u64, mesh: u64) -> i32 {
    if crate::hv::current_hull_guest_context_vm_id().is_some() {
        guest_rc(trueos_vm::vmcall::OP_BP_VGPU_RETAINED_MESH_DESTROY, device, mesh, &[])
    } else {
        broker_retained_mesh_destroy(direct_principal(), device, mesh)
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn trueos_cabi_vgpu_retained_frame_submit(
    device: u64,
    queue: u64,
    submit: *const v::vgpu::RetainedFrameSubmit,
    out_point: *mut v::vgpu::TimelinePoint,
) -> i32 {
    if submit.is_null() || out_point.is_null() {
        return -14;
    }
    let submit = unsafe { submit.read() };
    let payload = unsafe {
        core::slice::from_raw_parts(
            (&submit as *const v::vgpu::RetainedFrameSubmit).cast::<u8>(),
            core::mem::size_of::<v::vgpu::RetainedFrameSubmit>(),
        )
    };
    let result = if crate::hv::current_hull_guest_context_vm_id().is_some() {
        guest_record(trueos_vm::vmcall::OP_BP_VGPU_RETAINED_FRAME_SUBMIT, device, queue, payload)
    } else {
        broker_retained_frame_submit(direct_principal(), device, queue, submit)
    };
    match result {
        Ok(point) => {
            unsafe { out_point.write(point) };
            0
        }
        Err(rc) => rc,
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn trueos_cabi_vgpu_retained_frame_submit_v2(
    device: u64,
    queue: u64,
    submit: *const v::vgpu::RetainedFrameSubmitV2,
    out_point: *mut v::vgpu::TimelinePoint,
) -> i32 {
    if submit.is_null() || out_point.is_null() {
        return -14;
    }
    let submit = unsafe { submit.read() };
    let payload = unsafe {
        core::slice::from_raw_parts(
            (&submit as *const v::vgpu::RetainedFrameSubmitV2).cast::<u8>(),
            core::mem::size_of::<v::vgpu::RetainedFrameSubmitV2>(),
        )
    };
    let result = if crate::hv::current_hull_guest_context_vm_id().is_some() {
        guest_record(trueos_vm::vmcall::OP_BP_VGPU_RETAINED_FRAME_SUBMIT_V2, device, queue, payload)
    } else {
        broker_retained_frame_submit_v2(direct_principal(), device, queue, submit)
    };
    match result {
        Ok(point) => {
            unsafe { out_point.write(point) };
            0
        }
        Err(rc) => rc,
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn trueos_cabi_vgpu_retained_frame_submit_v3(
    device: u64,
    queue: u64,
    submit: *const v::vgpu::RetainedFrameSubmitV3,
    out_point: *mut v::vgpu::TimelinePoint,
) -> i32 {
    if submit.is_null() || out_point.is_null() {
        return -14;
    }
    let submit = unsafe { submit.read() };
    let payload = unsafe {
        core::slice::from_raw_parts(
            (&submit as *const v::vgpu::RetainedFrameSubmitV3).cast::<u8>(),
            core::mem::size_of::<v::vgpu::RetainedFrameSubmitV3>(),
        )
    };
    let result = if crate::hv::current_hull_guest_context_vm_id().is_some() {
        guest_record(trueos_vm::vmcall::OP_BP_VGPU_RETAINED_FRAME_SUBMIT_V3, device, queue, payload)
    } else {
        broker_retained_frame_submit_v3(direct_principal(), device, queue, submit)
    };
    match result {
        Ok(point) => {
            unsafe { out_point.write(point) };
            0
        }
        Err(rc) => rc,
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn trueos_cabi_vgpu_retained_frame_submit_v4(
    device: u64,
    queue: u64,
    submit: *const v::vgpu::RetainedFrameSubmitV4,
    out_point: *mut v::vgpu::TimelinePoint,
) -> i32 {
    if submit.is_null() || out_point.is_null() {
        return -14;
    }
    let submit = unsafe { submit.read() };
    let payload = unsafe {
        core::slice::from_raw_parts(
            (&submit as *const v::vgpu::RetainedFrameSubmitV4).cast::<u8>(),
            core::mem::size_of::<v::vgpu::RetainedFrameSubmitV4>(),
        )
    };
    let result = if crate::hv::current_hull_guest_context_vm_id().is_some() {
        guest_record(trueos_vm::vmcall::OP_BP_VGPU_RETAINED_FRAME_SUBMIT_V4, device, queue, payload)
    } else {
        broker_retained_frame_submit_v4(direct_principal(), device, queue, submit)
    };
    match result {
        Ok(point) => {
            unsafe { out_point.write(point) };
            0
        }
        Err(rc) => rc,
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn trueos_cabi_vgpu_buffer_destroy(device: u64, buffer: u64) -> i32 {
    if crate::hv::current_hull_guest_context_vm_id().is_some() {
        guest_rc(trueos_vm::vmcall::OP_BP_VGPU_BUFFER_DESTROY, device, buffer, &[])
    } else {
        broker_buffer_destroy(direct_principal(), device, buffer)
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn trueos_cabi_vgpu_buffer_write(
    device: u64,
    buffer: u64,
    offset: usize,
    data: *const u8,
    data_len: usize,
) -> isize {
    if data_len != 0 && data.is_null() {
        return -14;
    }
    let bytes = if data_len == 0 {
        &[]
    } else {
        unsafe { core::slice::from_raw_parts(data, data_len) }
    };
    if crate::hv::current_hull_guest_context_vm_id().is_none() {
        return broker_buffer_write(direct_principal(), device, buffer, offset, bytes)
            .map(|count| count as isize)
            .unwrap_or_else(|rc| rc as isize);
    }
    let chunk_cap = trueos_vm::vmcall::PAYLOAD_CAP.saturating_sub(8);
    let mut written = 0usize;
    while written < bytes.len() {
        let count = core::cmp::min(chunk_cap, bytes.len() - written);
        let mut request = alloc::vec::Vec::with_capacity(8 + count);
        request.extend_from_slice(&(offset + written).to_le_bytes());
        request.extend_from_slice(&bytes[written..written + count]);
        let rc = guest_rc(trueos_vm::vmcall::OP_BP_VGPU_BUFFER_WRITE, device, buffer, &request);
        if rc < 0 {
            return if written == 0 {
                rc as isize
            } else {
                written as isize
            };
        }
        if rc as usize != count {
            return if written == 0 { -5 } else { written as isize };
        }
        written += count;
    }
    written as isize
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn trueos_cabi_vgpu_buffer_read(
    device: u64,
    buffer: u64,
    offset: usize,
    out: *mut u8,
    out_len: usize,
) -> isize {
    if out_len != 0 && out.is_null() {
        return -14;
    }
    let out = if out_len == 0 {
        &mut []
    } else {
        unsafe { core::slice::from_raw_parts_mut(out, out_len) }
    };
    if crate::hv::current_hull_guest_context_vm_id().is_none() {
        return broker_buffer_read(direct_principal(), device, buffer, offset, out)
            .map(|count| count as isize)
            .unwrap_or_else(|rc| rc as isize);
    }
    let mut read = 0usize;
    while read < out.len() {
        let count = core::cmp::min(trueos_vm::vmcall::PAYLOAD_CAP, out.len() - read);
        let mut request = [0u8; 16];
        request[..8].copy_from_slice(&(offset + read).to_le_bytes());
        request[8..].copy_from_slice(&(count as u64).to_le_bytes());
        let (status, got) = trueos_vm::vmcall::call_with_payload(
            trueos_vm::vmcall::OP_BP_VGPU_BUFFER_READ,
            device,
            buffer,
            &request,
            &mut out[read..read + count],
        );
        if status != trueos_vm::vmcall::STATUS_OK {
            return if read == 0 { -5 } else { read as isize };
        }
        if (got as i64) < 0 {
            return if read == 0 {
                got as i64 as isize
            } else {
                read as isize
            };
        }
        let got = got as usize;
        if got == 0 || got > count {
            break;
        }
        read += got;
    }
    read as isize
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn trueos_cabi_vgpu_buffer_info(
    device: u64,
    buffer: u64,
    out_info: *mut v::vgpu::BufferInfo,
) -> i32 {
    if out_info.is_null() {
        return -14;
    }
    let result = if crate::hv::current_hull_guest_context_vm_id().is_some() {
        guest_record(trueos_vm::vmcall::OP_BP_VGPU_BUFFER_INFO, device, buffer, &[])
    } else {
        broker_buffer_info(direct_principal(), device, buffer)
    };
    match result {
        Ok(info) => {
            unsafe { out_info.write(info) };
            0
        }
        Err(rc) => rc,
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn trueos_cabi_vgpu_vvideo_create(
    device: u64,
    guest_va: u64,
    bytes: usize,
    usage: u32,
    out_buffer: *mut u64,
) -> i32 {
    if out_buffer.is_null() {
        return -14;
    }
    let result = if crate::hv::current_hull_guest_context_vm_id().is_some() {
        let mut request = [0u8; 12];
        request[..8].copy_from_slice(&(bytes as u64).to_le_bytes());
        request[8..].copy_from_slice(&usage.to_le_bytes());
        guest_handle(trueos_vm::vmcall::OP_BP_VGPU_VVIDEO_CREATE, device, guest_va, &request)
    } else {
        let principal = direct_principal();
        if !matches!(principal, Principal::HullGuest(_)) {
            return -95;
        }
        broker_vvideo_create(principal, device, guest_va, bytes, usage)
    };
    match result {
        Ok(handle) => {
            unsafe { out_buffer.write(handle) };
            0
        }
        Err(rc) => rc,
    }
}

fn guest_vvideo_range(op: u32, device: u64, buffer: u64, offset: usize, bytes: usize) -> i32 {
    if crate::hv::current_hull_guest_context_vm_id().is_some() {
        let mut request = [0u8; 16];
        request[..8].copy_from_slice(&(offset as u64).to_le_bytes());
        request[8..].copy_from_slice(&(bytes as u64).to_le_bytes());
        return guest_rc(op, device, buffer, &request);
    }

    let principal = direct_principal();
    if !matches!(principal, Principal::HullGuest(_)) {
        return -95;
    }
    if op == trueos_vm::vmcall::OP_BP_VGPU_VVIDEO_FLUSH {
        broker_vvideo_flush(principal, device, buffer, offset, bytes)
    } else if op == trueos_vm::vmcall::OP_BP_VGPU_VVIDEO_INVALIDATE {
        broker_vvideo_invalidate(principal, device, buffer, offset, bytes)
    } else {
        -95
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn trueos_cabi_vgpu_vvideo_flush(
    device: u64,
    buffer: u64,
    offset: usize,
    bytes: usize,
) -> i32 {
    guest_vvideo_range(trueos_vm::vmcall::OP_BP_VGPU_VVIDEO_FLUSH, device, buffer, offset, bytes)
}

#[unsafe(no_mangle)]
pub extern "C" fn trueos_cabi_vgpu_vvideo_invalidate(
    device: u64,
    buffer: u64,
    offset: usize,
    bytes: usize,
) -> i32 {
    guest_vvideo_range(
        trueos_vm::vmcall::OP_BP_VGPU_VVIDEO_INVALIDATE,
        device,
        buffer,
        offset,
        bytes,
    )
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn trueos_cabi_vgpu_queue_create(
    device: u64,
    class: u32,
    out_queue: *mut u64,
) -> i32 {
    if out_queue.is_null() {
        return -14;
    }
    let result = if crate::hv::current_hull_guest_context_vm_id().is_some() {
        guest_handle(trueos_vm::vmcall::OP_BP_VGPU_QUEUE_CREATE, device, class as u64, &[])
    } else {
        broker_queue_create(direct_principal(), device, class)
    };
    match result {
        Ok(handle) => {
            unsafe { out_queue.write(handle) };
            0
        }
        Err(rc) => rc,
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn trueos_cabi_vgpu_queue_destroy(device: u64, queue: u64) -> i32 {
    if crate::hv::current_hull_guest_context_vm_id().is_some() {
        guest_rc(trueos_vm::vmcall::OP_BP_VGPU_QUEUE_DESTROY, device, queue, &[])
    } else {
        broker_queue_destroy(direct_principal(), device, queue)
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn trueos_cabi_vgpu_submit_control_nop(
    device: u64,
    queue: u64,
    out_point: *mut v::vgpu::TimelinePoint,
) -> i32 {
    if out_point.is_null() {
        return -14;
    }
    let result = if crate::hv::current_hull_guest_context_vm_id().is_some() {
        guest_record(trueos_vm::vmcall::OP_BP_VGPU_SUBMIT_CONTROL_NOP, device, queue, &[])
    } else {
        broker_submit_control_nop(direct_principal(), device, queue)
    };
    match result {
        Ok(point) => {
            unsafe { out_point.write(point) };
            0
        }
        Err(rc) => rc,
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn trueos_cabi_vgpu_timeline(
    device: u64,
    queue: u64,
    out_status: *mut v::vgpu::TimelineStatus,
) -> i32 {
    if out_status.is_null() {
        return -14;
    }
    let result = if crate::hv::current_hull_guest_context_vm_id().is_some() {
        guest_record(trueos_vm::vmcall::OP_BP_VGPU_TIMELINE, device, queue, &[])
    } else {
        broker_timeline(direct_principal(), device, queue)
    };
    match result {
        Ok(status) => {
            unsafe { out_status.write(status) };
            0
        }
        Err(rc) => rc,
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn trueos_cabi_vgpu_wait(device: u64, queue: u64, value: u64) -> i32 {
    if crate::hv::current_hull_guest_context_vm_id().is_some() {
        guest_rc(trueos_vm::vmcall::OP_BP_VGPU_WAIT, device, queue, &value.to_le_bytes())
    } else {
        broker_wait(direct_principal(), device, queue, value)
    }
}

pub(crate) fn broker_retained_textured_frame_v1(
    principal: Principal,
    device: u64,
    queue: u64,
    submit: v::vgpu::RetainedTexturedFrameV1,
) -> Result<v::vgpu::TimelinePoint, i32> {
    let owner = ui4_owner(principal)?;
    let completed = vgpu::submit_ui4_retained_frame(
        principal,
        owner,
        DeviceHandle::from_raw(device),
        QueueHandle::from_raw(queue),
        submit.frame,
        None,
        None,
        None,
        Some(submit),
    )
    .map_err(|e| e.errno())?;
    complete_retained_frame(owner, completed)
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn trueos_cabi_vgpu_retained_textured_frame_v1(
    device: u64,
    queue: u64,
    submit: *const v::vgpu::RetainedTexturedFrameV1,
    out_point: *mut v::vgpu::TimelinePoint,
) -> i32 {
    if submit.is_null() || out_point.is_null() {
        return -14;
    }
    let submit = unsafe { submit.read() };
    let payload = unsafe {
        core::slice::from_raw_parts(
            (&submit as *const v::vgpu::RetainedTexturedFrameV1).cast::<u8>(),
            core::mem::size_of::<v::vgpu::RetainedTexturedFrameV1>(),
        )
    };
    let result = if crate::hv::current_hull_guest_context_vm_id().is_some() {
        guest_record(
            trueos_vm::vmcall::OP_BP_VGPU_RETAINED_TEXTURED_FRAME_V1,
            device,
            queue,
            payload,
        )
    } else {
        broker_retained_textured_frame_v1(direct_principal(), device, queue, submit)
    };
    match result {
        Ok(point) => {
            unsafe { out_point.write(point) };
            0
        }
        Err(rc) => rc,
    }
}
