//! Body position production for the ordinary resident indexed renderer.

use super::{emomodel_skin::*, *};
use crate::intel::{
    gpgpu::{self, EmomodelSkinGpu},
    render::ResidentTriangleMesh,
};

const MAX_BIND_ROWS: usize = 32_768;
const MAX_INDEX_CAPACITY: usize = 4_194_304;
const XYZUV_BYTES: usize = size_of::<[f32; 5]>();
const XYZ_BYTES: usize = size_of::<[f32; 3]>();
const UV_BYTES: usize = XYZUV_BYTES - XYZ_BYTES;

pub(super) struct LiveSkin {
    window: u32,
    bind: Vec<u8>,
    joint_count: usize,
    output_vertices: usize,
    pub(super) capacities: (usize, usize),
    pub(super) charge: usize,
    producer: Option<EmomodelSkinGpu>,
    disabled: bool,
    reported: bool,
}

pub(crate) struct LiveSkinFrame<'a> {
    pub(crate) palette: &'a [u8],
    pub(crate) view_projection: &'a [f32; 16],
    pub(crate) packed_bytes: Option<usize>,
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
        && vertex_capacity != 0
        && (3..=MAX_INDEX_CAPACITY).contains(&index_capacity))
    .then_some(bytes)
}

fn word(bytes: &[u8; 4]) -> u32 {
    u32::from_le_bytes(*bytes)
}

fn bind_output_vertices(
    bind: &[u8],
    joint_count: usize,
    vertex_capacity: usize,
) -> Result<usize, i32> {
    // The full drawable includes CPU-staged effects and indices. Only the
    // prefix addressed by the skin rows needs an alias in compute PPGTT.
    let output_limit = vertex_capacity.min(gpgpu::EMOMODEL_SKIN_OUTPUT_MAX_VERTICES);
    let mut previous = None;
    for row in bind.as_chunks::<BIND_STRIDE>().0 {
        let fields = row.as_chunks::<4>().0;
        let destination = word(&fields[3]) as usize;
        let weights = fields[10..].iter().map(|bytes| f32::from_bits(word(bytes)));
        if destination >= output_limit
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
    previous.map(|last| last + 1).ok_or(-22)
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
    let output_vertices = bind_output_vertices(&bind, joint_count, vertex_capacity)?;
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
        output_vertices,
        capacities: (vertex_capacity, index_capacity),
        charge,
        producer: None,
        disabled: false,
        reported: false,
    });
    Ok(())
}

impl LiveSkin {
    pub(super) fn packed_bytes(&self, vertex_count: usize, index_count: usize) -> Option<usize> {
        if vertex_count < self.output_vertices
            || vertex_count > self.capacities.0
            || index_count > self.capacities.1
        {
            return None;
        }
        vertex_count
            .checked_mul(XYZUV_BYTES)?
            .checked_sub(XYZ_BYTES * (self.bind.len() / BIND_STRIDE))
    }

    pub(super) fn unpack_vertices(
        &self,
        packed: &[u8],
        vertices: &mut Vec<[f32; 5]>,
    ) {
        unpack_vertices(&self.bind, packed, vertices);
    }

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
        if self.disabled || self.output_vertices > mesh.vertex_count as usize {
            return Ok(false);
        }
        if self.producer.is_none() {
            self.producer = Some(gpgpu::prepare_emomodel_skin_positions(
                mesh.storage_phys,
                mesh.storage_bytes,
                self.output_vertices,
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

fn append_xyzuv(vertices: &mut Vec<[f32; 5]>, bytes: &[u8]) {
    debug_assert!(bytes.len().is_multiple_of(XYZUV_BYTES));
    let rows = bytes.len() / XYZUV_BYTES;
    let next_len = vertices.len() + rows;
    let destination = &mut vertices.spare_capacity_mut()[..rows];
    // The stream is little-endian on x86-64 and every bit pattern of f32 is
    // initialized. The resident mesh validator checks finiteness before draw.
    unsafe {
        core::ptr::copy_nonoverlapping(bytes.as_ptr(), destination.as_mut_ptr().cast(), bytes.len());
        vertices.set_len(next_len);
    }
}

fn unpack_vertices(bind: &[u8], mut packed: &[u8], vertices: &mut Vec<[f32; 5]>) {
    for row in bind.as_chunks::<BIND_STRIDE>().0 {
        let destination = word(row[12..16].try_into().unwrap()) as usize;
        let (cpu, remainder) = packed.split_at((destination - vertices.len()) * XYZUV_BYTES);
        append_xyzuv(vertices, cpu);
        let (uv, remainder) = remainder.split_at(UV_BYTES);
        let [u, v] = uv.as_chunks::<4>().0 else {
            unreachable!("packed skin UV pair");
        };
        vertices.push([0.0, 0.0, 0.0, f32::from_le_bytes(*u), f32::from_le_bytes(*v)]);
        packed = remainder;
    }
    append_xyzuv(vertices, packed);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bind_row(destination: u32) -> [u8; BIND_STRIDE] {
        let mut row = [0; BIND_STRIDE];
        row[12..16].copy_from_slice(&destination.to_le_bytes());
        row[40..44].copy_from_slice(&1.0f32.to_le_bytes());
        row
    }

    #[test]
    fn large_drawable_maps_only_the_prefix_referenced_by_skinning() {
        let output_limit = gpgpu::EMOMODEL_SKIN_OUTPUT_MAX_VERTICES;
        let vertex_capacity = output_limit + 1;
        let rows = [bind_row(2), bind_row((output_limit - 1) as u32)];
        assert_eq!(
            bind_size(rows.as_flattened().len(), 1, vertex_capacity, 3),
            Some(2 * BIND_STRIDE)
        );
        assert_eq!(
            bind_output_vertices(rows.as_flattened(), 1, vertex_capacity),
            Ok(output_limit)
        );
        assert_eq!(
            bind_output_vertices(rows.as_flattened(), 1, output_limit - 1),
            Err(-22)
        );
        assert_eq!(
            bind_output_vertices(&bind_row(output_limit as u32), 1, vertex_capacity),
            Err(-22)
        );
    }

    #[test]
    fn packed_vertices_interleave_gpu_uvs_and_complete_cpu_rows() {
        let bind = [bind_row(0), bind_row(2)];
        let payload = [0.25f32, 0.5, 1.0, 2.0, 3.0, 0.75, 1.0, 0.5, 0.75];
        let packed: Vec<_> = payload.into_iter().flat_map(f32::to_le_bytes).collect();
        let mut vertices = Vec::with_capacity(3);
        unpack_vertices(bind.as_flattened(), &packed, &mut vertices);
        assert_eq!(
            vertices,
            [
                [0.0, 0.0, 0.0, 0.25, 0.5],
                [1.0, 2.0, 3.0, 0.75, 1.0],
                [0.0, 0.0, 0.0, 0.5, 0.75],
            ]
        );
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
    let packed = frame.packed_bytes.is_some();
    let result = match skin.skin(mesh, frame) {
        Ok(true) if !skin.reported => Ok(Some(skin.bind.len() / BIND_STRIDE)),
        Ok(false) if packed => Err(VgpuError::SkinUnavailable),
        Err("emomodel-skin-rcs-busy" | "emomodel-skin-in-use") if packed => Err(VgpuError::Busy),
        Ok(_) | Err("emomodel-skin-rcs-busy" | "emomodel-skin-in-use") => Ok(None),
        Err(reason @ "emomodel-skin-retirement-uncertain") => {
            crate::log_warn!(target: "vgpu"; "EmoModel live skin unretired: {}\n", reason);
            Err(VgpuError::DeviceLost)
        }
        Err(reason) => {
            // All other failures happen before the producer can write XYZ.
            // The complete CPU staging payload is still ready to draw.
            skin.disabled = true;
            if packed {
                crate::log_error!(target: "vgpu";
                    "EmoModel packed skin failed before draw: {}\n", reason);
                Err(VgpuError::SkinUnavailable)
            } else {
                crate::log_warn!(target: "vgpu";
                    "EmoModel live skin unavailable, using CPU vertices: {}\n", reason);
                Ok(None)
            }
        }
    };
    let mut broker = BROKER.lock();
    let device = lookup_device_mut(&mut broker, device_handle, principal)?;
    device.indexed_stream.live_skin = Some(skin);
    if matches!(result, Err(VgpuError::DeviceLost)) {
        // Compute never touches the UI4 target. Leave the imported surface
        // discardable while quarantining the only potentially active mesh.
        device.indexed_stream.quarantined = true;
    }
    result
}
