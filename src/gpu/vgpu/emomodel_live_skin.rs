//! Body position production for the ordinary resident indexed renderer.

use super::{emomodel_skin::*, *};
use crate::intel::{
    gpgpu::{self, EmomodelSkinGpu},
    render::ResidentTriangleMesh,
};

const MAX_BIND_ROWS: usize = 32_768;
const MAX_INDEX_CAPACITY: usize = 4_194_304;

pub(super) struct LiveSkin {
    window: u32,
    bind: Vec<u8>,
    joint_count: usize,
    max_destination: usize,
    pub(super) capacities: (usize, usize),
    pub(super) charge: usize,
    producer: Option<EmomodelSkinGpu>,
    disabled: bool,
    reported: bool,
}

pub(crate) struct LiveSkinFrame<'a> {
    pub(crate) palette: &'a [u8],
    pub(crate) view_projection: &'a [f32; 16],
}

pub(super) fn adapter_supported(adapter: PhysicalAdapterInfo) -> bool {
    (adapter.vendor_id, adapter.device_id, adapter.revision_id) == (0x8086, 0x4680, 0x0c)
}

pub(crate) fn bind_size(
    bytes: usize,
    joint_count: usize,
    vertex_capacity: usize,
    index_capacity: usize,
) -> Option<usize> {
    (bytes.is_multiple_of(BIND_STRIDE)
        && (1..=MAX_BIND_ROWS).contains(&(bytes / BIND_STRIDE))
        && (1..=MAX_JOINTS).contains(&joint_count)
        && (1..=gpgpu::EMOMODEL_SKIN_OUTPUT_MAX_VERTICES).contains(&vertex_capacity)
        && (3..=MAX_INDEX_CAPACITY).contains(&index_capacity))
    .then_some(bytes)
}

fn word(bytes: &[u8; 4]) -> u32 {
    u32::from_le_bytes(*bytes)
}

pub(crate) fn create(
    principal: Principal,
    device_handle: DeviceHandle,
    window: u32,
    bind: Vec<u8>,
    joint_count: usize,
    vertex_capacity: usize,
    index_capacity: usize,
) -> Result<(), i32> {
    bind_size(bind.len(), joint_count, vertex_capacity, index_capacity).ok_or(-22)?;
    if !physical_device().is_some_and(|device| adapter_supported(device.adapter_info())) {
        return Err(VgpuError::Unsupported.errno());
    }
    let mut previous = None;
    for row in bind.as_chunks::<BIND_STRIDE>().0 {
        let fields = row.as_chunks::<4>().0;
        let destination = word(&fields[3]) as usize;
        let weights = fields[10..].iter().map(|bytes| f32::from_bits(word(bytes)));
        if destination >= vertex_capacity
            || previous.is_some_and(|previous| destination <= previous)
            || (word(&fields[4]) | word(&fields[5])) != 0
            || !fields[..3]
                .iter()
                .all(|bytes| f32::from_bits(word(bytes)).is_finite())
            || fields[6..10]
                .iter()
                .any(|bytes| word(bytes) as usize >= joint_count)
            || !weights.clone().all(|weight| (0.0..=1.0).contains(&weight))
            || (weights.sum::<f32>() - 1.0).abs() > 0.001
        {
            return Err(-22);
        }
        previous = Some(destination);
    }
    // Reserve the immutable copy and the eventual DMA upload, including padding.
    let charge = 2 * bind.len() + joint_count * MATRIX_BYTES + 2 * PAGE_BYTES;
    let mesh_bytes = crate::intel::render::resident_streaming_textured_indexed_mesh_storage_bytes(
        vertex_capacity,
        index_capacity,
    )
    .ok_or(-22)?;
    let mut broker = BROKER.lock();
    let device =
        lookup_device_mut(&mut broker, device_handle, principal).map_err(VgpuError::errno)?;
    ensure_live(device).map_err(VgpuError::errno)?;
    if !device.capabilities.contains(Capabilities::RENDER)
        || !device.capabilities.contains(Capabilities::PRESENT)
    {
        return Err(VgpuError::PermissionDenied.errno());
    }
    // Registration precedes the first indexed submission so the mesh can
    // always retain the same backing pages once mapped by the compute producer.
    if device.indexed_stream.live_skin.is_some()
        || device.indexed_stream.lease.is_some()
        || device.indexed_stream.mesh.is_some()
    {
        return Err(VgpuError::Busy.errno());
    }
    if device.memory_used.saturating_add(charge + mesh_bytes) > device.quota.memory_bytes {
        return Err(VgpuError::QuotaExceeded.errno());
    }
    device.memory_used += charge;
    device.indexed_stream.live_skin = Some(LiveSkin {
        window,
        bind,
        joint_count,
        max_destination: previous.expect("at least one bind row"),
        capacities: (vertex_capacity, index_capacity),
        charge,
        producer: None,
        disabled: false,
        reported: false,
    });
    Ok(())
}

impl LiveSkin {
    pub(super) fn accepts(&self, window: u32, frame: &LiveSkinFrame<'_>) -> bool {
        self.window == window
            && frame.palette.len() == self.joint_count * MATRIX_BYTES
            && frame.view_projection.iter().all(|value| value.is_finite())
            && frame
                .palette
                .as_chunks::<4>()
                .0
                .iter()
                .all(|bytes| f32::from_bits(word(bytes)).is_finite())
    }

    fn skin(
        &mut self,
        mesh: &ResidentTriangleMesh,
        frame: &LiveSkinFrame<'_>,
    ) -> Result<bool, &'static str> {
        if self.disabled || self.max_destination >= mesh.vertex_count as usize {
            return Ok(false);
        }
        if self.producer.is_none() {
            self.producer = Some(gpgpu::prepare_emomodel_skin_positions(
                mesh.storage_phys,
                mesh.storage_bytes,
                self.capacities.0,
                &self.bind,
                self.joint_count,
            )?);
        }
        self.producer
            .as_mut()
            .expect("prepared live skin producer")
            .skin_positions(frame.palette, frame.view_projection)?;
        Ok(true)
    }

    pub(super) fn report_draw(&mut self) {
        self.reported = true;
    }

    pub(super) fn release(mut self) -> bool {
        self.producer.take().is_none_or(EmomodelSkinGpu::release)
    }
}

pub(super) fn produce(
    principal: Principal,
    device_handle: DeviceHandle,
    mesh: &ResidentTriangleMesh,
    frame: &LiveSkinFrame<'_>,
) -> Result<Option<usize>, VgpuError> {
    // The existing indexed stream lease keeps both this slot and the resident
    // mesh pinned while compute executes outside BROKER.
    let mut skin = {
        let mut broker = BROKER.lock();
        let device = lookup_device_mut(&mut broker, device_handle, principal)?;
        device
            .indexed_stream
            .live_skin
            .take()
            .ok_or(VgpuError::InvalidHandle)?
    };
    let result = match skin.skin(mesh, frame) {
        Ok(true) if !skin.reported => Ok(Some(skin.bind.len() / BIND_STRIDE)),
        Ok(_) | Err("emomodel-skin-rcs-busy" | "emomodel-skin-in-use") => Ok(None),
        Err(reason @ "emomodel-skin-retirement-uncertain") => {
            crate::log_warn!(target: "vgpu"; "EmoModel live skin unretired: {}\n", reason);
            Err(VgpuError::DeviceLost)
        }
        Err(reason) => {
            // All other failures happen before the producer can write XYZ.
            // The complete CPU staging payload is still ready to draw.
            crate::log_warn!(target: "vgpu";
                "EmoModel live skin unavailable, using CPU vertices: {}\n", reason);
            skin.disabled = true;
            Ok(None)
        }
    };
    let mut broker = BROKER.lock();
    let device = lookup_device_mut(&mut broker, device_handle, principal)?;
    device.indexed_stream.live_skin = Some(skin);
    if result.is_err() {
        // Compute never touches the UI4 target. Leave the imported surface
        // discardable while quarantining the only potentially active mesh.
        device.indexed_stream.quarantined = true;
    }
    result
}
