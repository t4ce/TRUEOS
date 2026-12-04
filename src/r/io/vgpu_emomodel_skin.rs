// Versioned guest wire contract for the bounded resident EmoModel draw.

use alloc::vec::Vec;

use super::vgpu_cabi::{direct_principal, guest_rc, guest_record, ui4_owner};
use crate::gpu::vgpu::{self, BufferHandle, DeviceHandle, Principal, QueueHandle, SurfaceHandle};

const EMOMODEL_SKIN_HEADER_BYTES: usize = size_of::<u64>() + 24 * size_of::<f32>();
const EMOMODEL_SKIN_PALETTE_BYTES: usize =
    vgpu::emomodel_skin::MAX_JOINTS * vgpu::emomodel_skin::MATRIX_BYTES;

pub(crate) fn broker_emomodel_skin_create(
    principal: Principal,
    device: u64,
    window: u64,
    payload: &[u8],
) -> Result<(), i32> {
    let window = u32::try_from(window).map_err(|_| -22)?;
    if !crate::ui4::blueprint_ui4::owns_vgpu_window(ui4_owner(principal)?, window) {
        return Err(-9);
    }
    let payload: [u8; 24] = payload.try_into().map_err(|_| -22)?;
    let staging = u64::from_le_bytes(payload[..8].try_into().unwrap());
    let [bind_bytes, index_count, width, joints] = core::array::from_fn(|i| {
        let start = 8 + i * 4;
        u32::from_le_bytes(payload[start..start + 4].try_into().unwrap())
    });
    let (bind_bytes, index_count) = (bind_bytes as usize, index_count as usize);
    let total =
        vgpu::emomodel_skin::staging_size(bind_bytes, index_count, width, joints).ok_or(-22)?;
    let device = DeviceHandle::from_raw(device);
    let mut bytes = Vec::new();
    bytes.try_reserve_exact(total).map_err(|_| -12)?;
    bytes.resize(total, 0);
    vgpu::read_buffer(
        principal,
        device,
        BufferHandle::from_raw(staging),
        0,
        &mut bytes,
    )
    .map_err(|error| error.errno())?;
    let (bind, remainder) = bytes.split_at(bind_bytes);
    let (index_bytes, rgba) = remainder.split_at(index_count * size_of::<u32>());
    let mut indices = Vec::new();
    indices.try_reserve_exact(index_count).map_err(|_| -12)?;
    indices.extend(
        index_bytes
            .as_chunks::<4>()
            .0
            .iter()
            .copied()
            .map(u32::from_le_bytes),
    );
    vgpu::emomodel_skin::create(
        principal, device, window, bind, &indices, rgba, width, joints,
    )
}

pub(crate) fn broker_emomodel_skin_submit(
    principal: Principal,
    device: u64,
    queue: u64,
    payload: &[u8],
) -> Result<v::vgpu::TimelinePoint, i32> {
    let owner = ui4_owner(principal)?;
    let (header, bytes) = payload
        .split_at_checked(EMOMODEL_SKIN_HEADER_BYTES)
        .ok_or(-22)?;
    if bytes.is_empty()
        || bytes.len() > EMOMODEL_SKIN_PALETTE_BYTES
        || !bytes
            .len()
            .is_multiple_of(vgpu::emomodel_skin::MATRIX_BYTES)
    {
        return Err(-22);
    }
    let surface = u64::from_le_bytes(header[..8].try_into().unwrap());
    let frame = core::array::from_fn(|i| {
        let start = 8 + i * 4;
        f32::from_le_bytes(header[start..start + 4].try_into().unwrap())
    });
    let mut palette = [0; EMOMODEL_SKIN_PALETTE_BYTES];
    palette[..bytes.len()].copy_from_slice(bytes);
    let completed = vgpu::emomodel_skin::submit(
        principal,
        DeviceHandle::from_raw(device),
        QueueHandle::from_raw(queue),
        SurfaceHandle::from_raw(surface),
        &palette[..bytes.len()],
        &frame,
    )?;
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

pub(crate) fn broker_emomodel_skin_destroy(
    principal: Principal,
    device: u64,
    window: u64,
) -> Result<(), i32> {
    let window = u32::try_from(window).map_err(|_| -22)?;
    vgpu::emomodel_skin::destroy(principal, DeviceHandle::from_raw(device), window)
        .map_err(|error| error.errno())
}

#[unsafe(no_mangle)]
pub extern "C" fn trueos_cabi_vgpu_emomodel_skin_create_v1(
    device: u64,
    window: u32,
    staging: u64,
    bind_bytes: u32,
    index_count: u32,
    width: u32,
    joints: u32,
) -> i32 {
    let mut payload = [0; 24];
    payload[..8].copy_from_slice(&staging.to_le_bytes());
    for (bytes, value) in
        payload[8..]
            .chunks_exact_mut(4)
            .zip([bind_bytes, index_count, width, joints])
    {
        bytes.copy_from_slice(&value.to_le_bytes());
    }
    let window = u64::from(window);
    if crate::hv::current_hull_guest_context_vm_id().is_some() {
        guest_rc(
            trueos_vm::vmcall::OP_BP_VGPU_EMOMODEL_SKIN_CREATE_V1,
            device,
            window,
            &payload,
        )
    } else {
        broker_emomodel_skin_create(direct_principal(), device, window, &payload)
            .err()
            .unwrap_or(0)
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn trueos_cabi_vgpu_emomodel_skin_submit_v1(
    device: u64,
    queue: u64,
    surface: u64,
    palette: *const u8,
    palette_bytes: usize,
    frame: *const f32,
    out: *mut v::vgpu::TimelinePoint,
) -> i32 {
    if palette.is_null()
        || frame.is_null()
        || !frame.is_aligned()
        || out.is_null()
        || !out.is_aligned()
    {
        return -14;
    }
    if palette_bytes == 0 || palette_bytes > EMOMODEL_SKIN_PALETTE_BYTES {
        return -22;
    }
    let mut payload = [0; EMOMODEL_SKIN_HEADER_BYTES + EMOMODEL_SKIN_PALETTE_BYTES];
    payload[..8].copy_from_slice(&surface.to_le_bytes());
    for (bytes, value) in payload[8..EMOMODEL_SKIN_HEADER_BYTES]
        .chunks_exact_mut(4)
        .zip(unsafe { core::slice::from_raw_parts(frame, 24) })
    {
        bytes.copy_from_slice(&value.to_le_bytes());
    }
    let payload = &mut payload[..EMOMODEL_SKIN_HEADER_BYTES + palette_bytes];
    payload[EMOMODEL_SKIN_HEADER_BYTES..]
        .copy_from_slice(unsafe { core::slice::from_raw_parts(palette, palette_bytes) });
    let result = if crate::hv::current_hull_guest_context_vm_id().is_some() {
        guest_record(
            trueos_vm::vmcall::OP_BP_VGPU_EMOMODEL_SKIN_SUBMIT_V1,
            device,
            queue,
            payload,
        )
    } else {
        broker_emomodel_skin_submit(direct_principal(), device, queue, payload)
    };
    match result {
        Ok(point) => {
            unsafe { out.write(point) };
            0
        }
        Err(rc) => rc,
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn trueos_cabi_vgpu_emomodel_skin_destroy_v1(device: u64, window: u32) -> i32 {
    let window = u64::from(window);
    if crate::hv::current_hull_guest_context_vm_id().is_some() {
        guest_rc(
            trueos_vm::vmcall::OP_BP_VGPU_EMOMODEL_SKIN_DESTROY_V1,
            device,
            window,
            &[],
        )
    } else {
        broker_emomodel_skin_destroy(direct_principal(), device, window)
            .err()
            .unwrap_or(0)
    }
}

const LIVE_SKIN_DRAW_BYTES: usize = size_of::<v::vgpu::IndexedDraw>();
const LIVE_SKIN_HEADER_BYTES: usize = LIVE_SKIN_DRAW_BYTES + 16 * size_of::<f32>();

pub(crate) fn broker_emomodel_live_skin_create(
    principal: Principal,
    device: u64,
    window: u64,
    payload: &[u8],
) -> Result<(), i32> {
    let window = u32::try_from(window).map_err(|_| -22)?;
    if !crate::ui4::blueprint_ui4::owns_vgpu_window(ui4_owner(principal)?, window) {
        return Err(-9);
    }
    let payload: [u8; 24] = payload.try_into().map_err(|_| -22)?;
    let staging = u64::from_le_bytes(payload[..8].try_into().unwrap());
    let [bind_bytes, joint_count, vertex_capacity, index_capacity] = core::array::from_fn(|i| {
        let start = 8 + i * 4;
        u32::from_le_bytes(payload[start..start + 4].try_into().unwrap()) as usize
    });
    let bind_bytes = vgpu::emomodel_live_skin::bind_size(
        bind_bytes,
        joint_count,
        vertex_capacity,
        index_capacity,
    )
    .ok_or(-22)?;
    let device = DeviceHandle::from_raw(device);
    let mut bind = Vec::new();
    bind.try_reserve_exact(bind_bytes).map_err(|_| -12)?;
    bind.resize(bind_bytes, 0);
    vgpu::read_buffer(
        principal,
        device,
        BufferHandle::from_raw(staging),
        0,
        &mut bind,
    )
    .map_err(|error| error.errno())?;
    vgpu::emomodel_live_skin::create(
        principal,
        device,
        window,
        bind,
        joint_count,
        vertex_capacity,
        index_capacity,
    )
}

pub(crate) fn broker_emomodel_live_skin_submit(
    principal: Principal,
    device: u64,
    queue: u64,
    payload: &[u8],
) -> Result<v::vgpu::TimelinePoint, i32> {
    let (header, bytes) = payload
        .split_at_checked(LIVE_SKIN_HEADER_BYTES)
        .ok_or(-22)?;
    if bytes.is_empty()
        || bytes.len() > EMOMODEL_SKIN_PALETTE_BYTES
        || !bytes
            .len()
            .is_multiple_of(vgpu::emomodel_skin::MATRIX_BYTES)
    {
        return Err(-22);
    }
    // IndexedDraw has only integer fields. The complete header is present
    // and may be unaligned in the VM request page.
    let mut draw = unsafe { core::ptr::read_unaligned(header.as_ptr().cast::<v::vgpu::IndexedDraw>()) };
    let packed_bytes = if draw.texture_reserved & v::vgpu::INDEXED_DRAW_EMOMODEL_PACKED_SKIN != 0 {
        draw.texture_reserved &= !v::vgpu::INDEXED_DRAW_EMOMODEL_PACKED_SKIN;
        Some(usize::try_from(core::mem::take(&mut draw.vertex_offset)).map_err(|_| -22)?)
    } else {
        None
    };
    let view_projection = core::array::from_fn(|i| {
        let start = LIVE_SKIN_DRAW_BYTES + i * 4;
        f32::from_le_bytes(header[start..start + 4].try_into().unwrap())
    });
    let mut palette = [0; EMOMODEL_SKIN_PALETTE_BYTES];
    palette[..bytes.len()].copy_from_slice(bytes);
    super::vgpu_cabi::broker_ui4_indexed_submit_with_skin(
        principal,
        device,
        queue,
        draw,
        Some(vgpu::emomodel_live_skin::LiveSkinFrame {
            palette: &palette[..bytes.len()],
            view_projection: &view_projection,
            packed_bytes,
        }),
    )
}

#[unsafe(no_mangle)]
pub extern "C" fn trueos_cabi_vgpu_emomodel_live_skin_create_v1(
    device: u64,
    window: u32,
    staging: u64,
    bind_bytes: u32,
    joint_count: u32,
    vertex_capacity: u32,
    index_capacity: u32,
) -> i32 {
    let mut payload = [0; 24];
    payload[..8].copy_from_slice(&staging.to_le_bytes());
    for (bytes, value) in payload[8..].chunks_exact_mut(4).zip([
        bind_bytes,
        joint_count,
        vertex_capacity,
        index_capacity,
    ]) {
        bytes.copy_from_slice(&value.to_le_bytes());
    }
    let window = u64::from(window);
    if crate::hv::current_hull_guest_context_vm_id().is_some() {
        guest_rc(
            trueos_vm::vmcall::OP_BP_VGPU_EMOMODEL_LIVE_SKIN_CREATE_V1,
            device,
            window,
            &payload,
        )
    } else {
        broker_emomodel_live_skin_create(direct_principal(), device, window, &payload)
            .err()
            .unwrap_or(0)
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn trueos_cabi_vgpu_emomodel_live_skin_submit_v1(
    device: u64,
    queue: u64,
    draw: *const v::vgpu::IndexedDraw,
    palette: *const u8,
    palette_bytes: usize,
    view_projection: *const f32,
    out: *mut v::vgpu::TimelinePoint,
) -> i32 {
    if draw.is_null()
        || !draw.is_aligned()
        || palette.is_null()
        || view_projection.is_null()
        || !view_projection.is_aligned()
        || out.is_null()
        || !out.is_aligned()
    {
        return -14;
    }
    if palette_bytes == 0 || palette_bytes > EMOMODEL_SKIN_PALETTE_BYTES {
        return -22;
    }
    let draw = unsafe { draw.read() };
    let mut payload = [0; LIVE_SKIN_HEADER_BYTES + EMOMODEL_SKIN_PALETTE_BYTES];
    // Serialize the indexed header without exposing Rust struct padding.
    macro_rules! field {
        ($($name:ident),+ $(,)?) => {$({
            let start = core::mem::offset_of!(v::vgpu::IndexedDraw, $name);
            let bytes = draw.$name.to_le_bytes();
            payload[start..start + bytes.len()].copy_from_slice(&bytes);
        })+};
    }
    field!(
        surface,
        pipeline,
        vertex_buffer,
        index_buffer,
        vertex_offset,
        index_offset,
        index_count,
        first_index,
        base_vertex,
        clear_rgba8_srgb,
        topology,
        sampled_texture,
        texture_width,
        texture_height,
        texture_pitch,
        sampler_flags,
        texture_reserved,
    );
    for (bytes, value) in payload[LIVE_SKIN_DRAW_BYTES..LIVE_SKIN_HEADER_BYTES]
        .chunks_exact_mut(4)
        .zip(unsafe { core::slice::from_raw_parts(view_projection, 16) })
    {
        bytes.copy_from_slice(&value.to_le_bytes());
    }
    let payload = &mut payload[..LIVE_SKIN_HEADER_BYTES + palette_bytes];
    payload[LIVE_SKIN_HEADER_BYTES..]
        .copy_from_slice(unsafe { core::slice::from_raw_parts(palette, palette_bytes) });
    let result = if crate::hv::current_hull_guest_context_vm_id().is_some() {
        guest_record(
            trueos_vm::vmcall::OP_BP_VGPU_EMOMODEL_LIVE_SKIN_SUBMIT_V1,
            device,
            queue,
            payload,
        )
    } else {
        broker_emomodel_live_skin_submit(direct_principal(), device, queue, payload)
    };
    match result {
        Ok(point) => {
            unsafe { out.write(point) };
            0
        }
        Err(rc) => rc,
    }
}
