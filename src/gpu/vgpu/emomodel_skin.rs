//! Bounded resident-mesh broker for the EmoModel GPU skinning study.

use super::*;
use crate::intel::{
    gpgpu::GpgpuRgba8Surface,
    render::{EmomodelSkin, EmomodelSkinDrawError},
};

pub(crate) const BIND_STRIDE: usize = 56;
pub(crate) const MATRIX_BYTES: usize = 48;
pub(crate) const MAX_JOINTS: usize = 256;
const MAX_VERTICES: usize = 32_768;
const MAX_INDICES: usize = 196_608;
const MAX_ATLAS_WIDTH: u32 = 4096;

#[derive(Default)]
pub(super) struct Slot {
    resident: Option<Resident>,
    busy: bool,
    quarantined: bool,
}

struct Resident {
    skin: EmomodelSkin,
    window: u32,
    palette_bytes: usize,
    charge: usize,
}

impl Slot {
    pub(super) fn busy(&self) -> bool {
        self.busy
    }

    pub(super) fn quarantined(&self) -> bool {
        self.quarantined
    }
}

pub(crate) fn staging_size(
    bind_bytes: usize,
    index_count: usize,
    width: u32,
    joint_count: u32,
) -> Option<usize> {
    (bind_bytes != 0
        && bind_bytes.is_multiple_of(BIND_STRIDE)
        && bind_bytes / BIND_STRIDE <= MAX_VERTICES
        && index_count != 0
        && index_count.is_multiple_of(3)
        && index_count <= MAX_INDICES
        && (1..=MAX_ATLAS_WIDTH).contains(&width)
        && (1..=MAX_JOINTS as u32).contains(&joint_count))
    .then(|| bind_bytes + index_count * size_of::<u32>() + width as usize * 4)
}

pub(crate) fn create(
    principal: Principal,
    device_handle: DeviceHandle,
    window: u32,
    bind: &[u8],
    indices: &[u32],
    rgba: &[u8],
    width: u32,
    joint_count: u32,
) -> Result<(), i32> {
    let input_bytes = staging_size(bind.len(), indices.len(), width, joint_count).ok_or(-22)?;
    if rgba.len() != width as usize * 4 {
        return Err(-22);
    }
    let palette_bytes = joint_count as usize * MATRIX_BYTES;
    // Account for bind data, both index windings, the position/UV output,
    // palette and allocation padding for separate page-backed resources.
    let charge = input_bytes
        + indices.len() * size_of::<u32>()
        + bind.len() / BIND_STRIDE * 20
        + palette_bytes
        + 16 * 1024;
    {
        let mut broker = BROKER.lock();
        let device =
            lookup_device_mut(&mut broker, device_handle, principal).map_err(VgpuError::errno)?;
        ensure_live(device).map_err(VgpuError::errno)?;
        if !device.capabilities.contains(Capabilities::RENDER)
            || !device.capabilities.contains(Capabilities::PRESENT)
        {
            return Err(VgpuError::PermissionDenied.errno());
        }
        if device.emomodel_skin.busy || device.emomodel_skin.resident.is_some() {
            return Err(VgpuError::Busy.errno());
        }
        if device.memory_used.saturating_add(charge) > device.quota.memory_bytes {
            return Err(VgpuError::QuotaExceeded.errno());
        }
        device.memory_used += charge;
        device.emomodel_skin.busy = true;
    }
    let created = EmomodelSkin::new(bind, indices, rgba, width, joint_count);
    let mut broker = BROKER.lock();
    let device =
        lookup_device_mut(&mut broker, device_handle, principal).map_err(VgpuError::errno)?;
    device.emomodel_skin.busy = false;
    match created {
        Ok(skin) => {
            device.emomodel_skin.resident = Some(Resident {
                skin,
                window,
                palette_bytes,
                charge,
            });
            ensure_live(device).map_err(VgpuError::errno)
        }
        Err(reason) => {
            device.memory_used -= charge;
            crate::log_warn!(target: "vgpu"; "EmoModel skin mesh creation: {}\n", reason);
            Err(if reason.contains("busy") || reason.contains("in-use") {
                VgpuError::Busy.errno()
            } else {
                VgpuError::Unsupported.errno()
            })
        }
    }
}

pub(crate) fn destroy(
    principal: Principal,
    device_handle: DeviceHandle,
    window: u32,
) -> Result<(), VgpuError> {
    let resident = {
        let mut broker = BROKER.lock();
        let device = lookup_device_mut(&mut broker, device_handle, principal)?;
        if device.emomodel_skin.quarantined {
            return Err(VgpuError::DeviceLost);
        }
        if device.emomodel_skin.busy {
            return Err(VgpuError::Busy);
        }
        let resident = device
            .emomodel_skin
            .resident
            .as_ref()
            .ok_or(VgpuError::InvalidHandle)?;
        if resident.window != window {
            return Err(VgpuError::InvalidHandle);
        }
        device.memory_used -= resident.charge;
        device.emomodel_skin.resident.take()
    };
    drop(resident);
    Ok(())
}

pub(crate) fn submit(
    principal: Principal,
    device_handle: DeviceHandle,
    queue_handle: QueueHandle,
    surface_handle: SurfaceHandle,
    palette: &[u8],
    frame: &[f32; 24],
) -> Result<Ui4SurfaceIndexedCompletion, i32> {
    let physical = require_physical().map_err(VgpuError::errno)?;
    let (mut resident, target, info, window, guest_gpu, vm) = {
        let mut broker = BROKER.lock();
        let device =
            lookup_device_mut(&mut broker, device_handle, principal).map_err(VgpuError::errno)?;
        ensure_live(device).map_err(VgpuError::errno)?;
        if device.emomodel_skin.busy
            || device.picasso_setup_in_flight
            || device.voxy_stream_in_flight
            || device.indexed_stream.lease.is_some()
        {
            return Err(VgpuError::Busy.errno());
        }
        let GpuVmBinding::Owned(vm) = device.gpuvm else {
            return Err(VgpuError::Unsupported.errno());
        };
        let epoch = device.epoch;
        let surface = lookup_surface_mut(device, surface_handle).map_err(VgpuError::errno)?;
        if surface.epoch != epoch || surface.in_flight != 1 {
            return Err(VgpuError::Busy.errno());
        }
        let window = surface.window_id;
        let guest_gpu = surface.gpu;
        let info = SurfaceInfo {
            handle: surface_handle,
            bytes: surface.bytes,
            width: surface.width,
            height: surface.height,
            pitch: surface.pitch,
        };
        let target = GpgpuRgba8Surface::new(
            surface.phys,
            surface.producer_gpu,
            surface.bytes,
            surface.width,
            surface.height,
            surface.pitch,
        )
        .ok_or(-22)?;
        let resident = device
            .emomodel_skin
            .resident
            .as_ref()
            .ok_or(VgpuError::InvalidHandle.errno())?;
        if resident.window != window || palette.len() != resident.palette_bytes {
            return Err(-22);
        }
        let queue = lookup_queue_mut(device, queue_handle).map_err(VgpuError::errno)?;
        if queue.class != QueueClass::Render || queue.in_flight != 0 {
            return Err(VgpuError::Busy.errno());
        }
        queue.in_flight = 1;
        lookup_surface_mut(device, surface_handle)
            .map_err(VgpuError::errno)?
            .in_flight = 2;
        device.emomodel_skin.busy = true;
        let resident = device
            .emomodel_skin
            .resident
            .take()
            .expect("validated skin resource");
        (resident, target, info, window, guest_gpu, vm)
    };
    let drawn = resident.skin.draw(palette, frame, target);
    let mut broker = BROKER.lock();
    let device =
        lookup_device_mut(&mut broker, device_handle, principal).map_err(VgpuError::errno)?;
    device.emomodel_skin.resident = Some(resident);
    device.emomodel_skin.busy = false;
    let queue = lookup_queue_mut(device, queue_handle).map_err(VgpuError::errno)?;
    queue.in_flight = 0;
    let release = match drawn {
        Ok(release) if release.matches(target.phys, target.bytes) => release,
        Ok(_) | Err(EmomodelSkinDrawError::RetirementUncertain(_)) => {
            if let Err(EmomodelSkinDrawError::RetirementUncertain(reason)) = drawn {
                crate::log_warn!(target: "vgpu"; "EmoModel skin unretired: {}\n", reason);
            }
            queue.timeline.failures = queue.timeline.failures.saturating_add(1);
            quarantine(device, surface_handle);
            return Err(VgpuError::DeviceLost.errno());
        }
        Err(error) => {
            lookup_surface_mut(device, surface_handle)
                .map_err(VgpuError::errno)?
                .in_flight = 1;
            return Err(match error {
                EmomodelSkinDrawError::Busy => VgpuError::Busy.errno(),
                EmomodelSkinDrawError::Invalid => -22,
                EmomodelSkinDrawError::Failed(reason) => {
                    crate::log_warn!(target: "vgpu"; "EmoModel skin draw failed: {}\n", reason);
                    -5
                }
                EmomodelSkinDrawError::RetirementUncertain(_) => unreachable!(),
            });
        }
    };
    if physical.unmap_gpuvm(vm, guest_gpu, info.bytes).is_err() {
        queue.timeline.failures = queue.timeline.failures.saturating_add(1);
        quarantine(device, surface_handle);
        return Err(VgpuError::DeviceLost.errno());
    }
    queue.timeline.submitted = queue.timeline.submitted.wrapping_add(1).max(1);
    queue.timeline.completed = queue.timeline.submitted;
    queue.timeline.last_physical_serial = release.sequence();
    let point = TimelinePoint {
        queue: queue_handle,
        value: queue.timeline.submitted,
        physical_serial: release.sequence(),
        physical_publish_sequence: release.sequence(),
    };
    let (slot, _) = decode_handle(surface_handle.raw()).map_err(VgpuError::errno)?;
    device.surfaces[slot].record = None;
    device.memory_used -= info.bytes;
    Ok(Ui4SurfaceIndexedCompletion {
        window_id: window,
        surface: info,
        release,
        point,
    })
}

fn quarantine(device: &mut VirtualDevice, surface: SurfaceHandle) {
    device.lost = true;
    device.emomodel_skin.quarantined = true;
    if let Ok(surface) = lookup_surface_mut(device, surface) {
        surface.in_flight = 3;
    }
}
