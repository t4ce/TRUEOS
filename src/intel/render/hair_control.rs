use crate::ui4;
use trueos_time::{Duration, Timer};

const HAIR_CONTROL_FIXTURE: &[u8] = include_bytes!("hair_control_fixture.bin");
const HAIR_CONTROL_EXTENT: u32 = 512;
const HAIR_CONTROL_STEP_NS: u64 = 100_000_000;
const HAIR_CONTROL_PREVIEW_NS: u64 = 12_000_000_000;
const HAIR_CONTROL_OWNER: ui4::WindowOwner = ui4::WindowOwner::Kernel;
const HAIR_CONTROL_CLEAR: [u8; 4] = [234, 229, 239, 255];
const HAIR_CONTROL_COLORS: [u8; 8] = [51, 35, 69, 255, 91, 71, 113, 255];
static HAIR_CONTROL_RUNNING: AtomicBool = AtomicBool::new(false);

pub(crate) struct HairControlPreviewResult {
    pub(crate) draws: u32,
    pub(crate) publications: u32,
    pub(crate) last_release: u64,
}

struct HairControlFixture {
    segments: &'static [u8],
    poses: &'static [u8],
    point_count: usize,
    pose_bytes: usize,
    pose_count: usize,
    view: [f32; 16],
}

impl HairControlFixture {
    fn load() -> Result<Self, &'static str> {
        let (header, bytes) = HAIR_CONTROL_FIXTURE
            .split_first_chunk::<16>()
            .ok_or("hair-control-fixture-header")?;
        let [pose_count, point_count, segment_count, reserved] =
            Self::words(header).map(|word| word as usize);
        if !(2..=64).contains(&pose_count)
            || !(2..=8192).contains(&point_count)
            || !(1..=8192).contains(&segment_count)
            || reserved != 0
        {
            return Err("hair-control-fixture-counts");
        }
        let pose_bytes = point_count * 3 * size_of::<f32>();
        let (segments, poses) = bytes
            .split_at_checked(segment_count * 16)
            .filter(|(_, poses)| poses.len() == pose_count * pose_bytes)
            .ok_or("hair-control-fixture-size")?;
        for record in segments.as_chunks::<16>().0 {
            let [start, end, width_a, width_b] = Self::words(record);
            if (start & 0x7fff_ffff) as usize >= point_count
                || end as usize >= point_count
                || ![width_a, width_b]
                    .into_iter()
                    .map(f32::from_bits)
                    .all(|width| (0.25..=8.0).contains(&width))
            {
                return Err("hair-control-fixture-segment");
            }
        }
        let mut min = [f32::INFINITY; 3];
        let mut max = [f32::NEG_INFINITY; 3];
        for point in poses.as_chunks::<12>().0 {
            for (axis, word) in point.as_chunks::<4>().0.iter().enumerate() {
                let value = f32::from_le_bytes(*word);
                if !value.is_finite() {
                    return Err("hair-control-fixture-point");
                }
                min[axis] = min[axis].min(value);
                max[axis] = max[axis].max(value);
            }
        }
        let center: [f32; 3] = core::array::from_fn(|i| (min[i] + max[i]) * 0.5);
        let planar_extent = (max[0] - min[0]).max(max[1] - min[1]);
        if planar_extent <= f32::EPSILON {
            return Err("hair-control-fixture-bounds");
        }
        let scale = 1.65 / planar_extent;
        let depth = 0.8 / (max[2] - min[2]).max(0.1);
        // Orthographic rear view, matching the side from which the back hair is visible.
        let view = [
            -scale,
            0.0,
            0.0,
            0.0,
            0.0,
            scale,
            0.0,
            0.0,
            0.0,
            0.0,
            -depth,
            0.0,
            scale * center[0],
            -scale * center[1],
            0.5 + depth * center[2],
            1.0,
        ];
        Ok(Self {
            segments,
            poses,
            point_count,
            pose_bytes,
            pose_count,
            view,
        })
    }

    fn words(record: &[u8; 16]) -> [u32; 4] {
        core::array::from_fn(|index| u32::from_le_bytes(record.as_chunks::<4>().0[index]))
    }

    fn segment_count(&self) -> usize {
        self.segments.len() / 16
    }

    fn pose(&self, index: usize) -> &'static [u8] {
        let start = index * self.pose_bytes;
        &self.poses[start..start + self.pose_bytes]
    }

    fn frame(&self, elapsed_ns: u64) -> ([usize; 2], [u32; 32]) {
        let last = self.pose_count - 1;
        let at = |step: usize| last - last.abs_diff(step % (2 * last));
        let tick = (elapsed_ns / HAIR_CONTROL_STEP_NS) as usize;
        let blend = (elapsed_ns % HAIR_CONTROL_STEP_NS) as f32 / HAIR_CONTROL_STEP_NS as f32;
        let half_pixel = (HAIR_CONTROL_EXTENT as f32).recip().to_bits();
        let mut header = [0; 32];
        header[..5].copy_from_slice(&[
            self.segment_count() as u32,
            self.point_count as u32,
            blend.to_bits(),
            half_pixel,
            half_pixel,
        ]);
        header[5..21].copy_from_slice(&self.view.map(f32::to_bits));
        ([at(tick), at(tick + 1)], header)
    }
}

struct HairControlWindow {
    session: ui4::WindowSessionId,
    window: ui4::WindowId,
    frame: ui4::FrameHandle,
}

impl HairControlWindow {
    fn open() -> Result<Self, &'static str> {
        let edge = HAIR_CONTROL_EXTENT;
        let output = ui4::OutputId::from_slot(0).ok_or("hair-control-output")?;
        let (width, height) = ui4::output_dimensions().ok_or("hair-control-display")?;
        if width < edge || height < edge {
            return Err("hair-control-display-size");
        }
        let frame = ui4::create_gpu_full_overwrite_frame(ui4::FrameSpec {
            output,
            content: ui4::FrameContent::BlueprintScene,
            cadence: ui4::FrameCadence::Dirty,
            buffering: ui4::FrameBuffering::Double,
            format: ui4::ScanoutFormat::Rgba8888Premultiplied,
            width: edge,
            height: edge,
            base_color: None,
        })
        .map_err(|_| "hair-control-frame")?;
        let session = match ui4::begin_additional_window_session(HAIR_CONTROL_OWNER) {
            Ok(session) => session,
            Err(_) => {
                let _ = ui4::destroy_frame(frame);
                return Err("hair-control-window-session");
            }
        };
        let window = match ui4::create_window(ui4::WindowCreate {
            owner: HAIR_CONTROL_OWNER,
            session,
            frame,
            output,
            plane: ui4::WindowPlane::Universal(ui4::ALPHA_OVERLAY_PLANE_SLOT as u8),
            placement: ui4::WindowPlacement {
                x: ((width - edge) / 2) as i32,
                y: ((height - edge) / 2) as i32,
                width: edge,
                height: edge,
                z: i32::MAX - 16,
                opacity: u8::MAX,
                visible: true,
            },
            interaction: ui4::WindowInteraction::MOVABLE_FRAME,
        }) {
            Ok(window) => window,
            Err(_) => {
                let _ = ui4::finish_window_session(HAIR_CONTROL_OWNER, session);
                let _ = ui4::destroy_frame(frame);
                return Err("hair-control-window-create");
            }
        };
        let _ = ui4::set_window_title(HAIR_CONTROL_OWNER, window, "Hair · GPU guide playback");
        Ok(Self {
            session,
            window,
            frame,
        })
    }
}

struct HairControlResources {
    mesh: Option<ResidentTriangleMesh>,
    palette: Option<ResidentSampledTexture>,
    compute: Option<crate::intel::gpgpu::HairControlGpu>,
    window: Option<HairControlWindow>,
    render_retired: bool,
}

impl Drop for HairControlResources {
    fn drop(&mut self) {
        if let Some(window) = self.window.take() {
            let _ = ui4::finish_window_session(HAIR_CONTROL_OWNER, window.session);
            if self.render_retired {
                ui4::retire_frame_when_released(window.frame);
            }
        }
        let compute_released = self.compute.take().is_none_or(|compute| compute.release());
        let mesh_released = self.render_retired
            && compute_released
            && self
                .mesh
                .as_ref()
                .is_none_or(release_resident_triangle_mesh);
        let palette_released = self.render_retired
            && self
                .palette
                .as_ref()
                .is_none_or(release_resident_sampled_texture);
        if mesh_released && palette_released {
            HAIR_CONTROL_RUNNING.store(false, Ordering::Release);
        } else {
            crate::log_warn!(target: "render";
                "hair-control: retaining preview backing after unproven release\n");
        }
    }
}

/// Preview the recorded guides through the GPU ribbon kernel and the native
/// textured draw. Each buffer is published only after its producer retires.
pub(crate) async fn preview_hair_control() -> Result<HairControlPreviewResult, &'static str> {
    let fixture = HairControlFixture::load()?;
    if HAIR_CONTROL_RUNNING.swap(true, Ordering::AcqRel) {
        return Err("hair-control-preview-busy");
    }
    let mut resources = HairControlResources {
        mesh: None,
        palette: None,
        compute: None,
        window: None,
        render_retired: true,
    };
    let segments = fixture.segment_count();
    let vertices = alloc::vec![[0.0; 5]; 4 * segments];
    let indices: Vec<u32> = (0..segments as u32)
        .flat_map(|segment| [0, 1, 2, 2, 1, 3].map(|index| 4 * segment + index))
        .collect();
    let mesh = resources
        .mesh
        .insert(create_resident_textured_triangle_mesh(&vertices, &indices)?);
    drop(vertices);
    drop(indices);
    let palette = resources
        .palette
        .insert(create_resident_sampled_rgba8_texture(
            2,
            1,
            8,
            0,
            &HAIR_CONTROL_COLORS,
        )?);
    let compute = resources
        .compute
        .insert(crate::intel::gpgpu::prepare_hair_control(
            mesh.storage_phys,
            mesh.storage_bytes,
            fixture.segments,
            fixture.point_count,
        )?);
    let window = resources.window.insert(HairControlWindow::open()?);
    let draw = ResidentSceneDraw {
        mesh,
        rgba: [255; 4],
        sampled_texture: Some(palette),
        fragment_contract: ResidentSceneFragmentContract::ClipPosition3UvTextureCopy,
        topology: ResidentScenePrimitiveTopology::TriangleList,
        depth_flags: None,
        viewport_translation_px: [0.0; 2],
        point_width_px: 0,
        line_width_px: 0.0,
        clip_adjacency: false,
    };
    let started = crate::chronos::monotonic_nanos();
    let mut published = None;
    let mut slot = 1;
    let mut report = HairControlPreviewResult {
        draws: 0,
        publications: 0,
        last_release: 0,
    };
    loop {
        let elapsed = crate::chronos::monotonic_nanos().saturating_sub(started);
        if elapsed >= HAIR_CONTROL_PREVIEW_NS
            || ui4::window_is_closed(HAIR_CONTROL_OWNER, window.window)
        {
            break;
        }
        let (pair, header) = fixture.frame(elapsed);
        let new_pair =
            (published != Some(pair)).then_some((fixture.pose(pair[0]), fixture.pose(pair[1])));
        let active = if new_pair.is_some() { slot ^ 1 } else { slot };
        match ui4::acquire_frame_buffer(window.frame) {
            Ok(lease) => {
                if let Err(error) = compute.expand(active, header, new_pair) {
                    let _ = ui4::cancel_frame_buffer(lease);
                    if error == "hair-control-rcs-busy" {
                        Timer::after(Duration::from_millis(22)).await;
                        continue;
                    }
                    return Err(error);
                }
                if new_pair.is_some() {
                    published = Some(pair);
                    slot = active;
                    report.publications += 1;
                }
                if let Some(release) =
                    draw_hair_control_frame(&draw, lease, &mut resources.render_retired)?
                {
                    let _ = ui4::mark_frame_buffer_fully_opaque(lease);
                    if ui4::publish_resident_scene_frame_buffer(lease, release).is_err() {
                        let _ = ui4::cancel_frame_buffer(lease);
                        return Err("hair-control-frame-publish");
                    }
                    ui4::publish_window_frame(
                        HAIR_CONTROL_OWNER,
                        window.window,
                        ui4::DamageRect::FULL,
                    )
                    .map_err(|_| "hair-control-window-publish")?;
                    report.draws += 1;
                    report.last_release = release.sequence();
                }
            }
            Err(ui4::FramePoolError::Busy) => {}
            Err(_) => return Err("hair-control-frame-acquire"),
        }
        Timer::after(Duration::from_millis(22)).await;
    }
    if report.draws == 0 {
        return Err("hair-control-no-draws");
    }
    Ok(report)
}

fn draw_hair_control_frame(
    draw: &ResidentSceneDraw<'_>,
    lease: ui4::FrameWriteLease,
    render_retired: &mut bool,
) -> Result<Option<ResidentSceneReleaseFence>, &'static str> {
    let target = match ui4::gpgpu_rgba_surface(lease) {
        Ok(target) => target,
        Err(_) => {
            let _ = ui4::cancel_frame_buffer(lease);
            return Err("hair-control-frame-target");
        }
    };
    *render_retired = false;
    let frame =
        match render_resident_triangle_scene_frame_premultiplied_with_opaque_depth_direct_to_surface(
            core::slice::from_ref(draw),
            Some(HAIR_CONTROL_CLEAR),
            target,
            false,
        ) {
            Err("render-busy" | "render-storage-busy") => {
                *render_retired = true;
                let _ = ui4::cancel_frame_buffer(lease);
                return Ok(None);
            }
            result => result?,
        };
    if let Some(error) = frame.completion_error() {
        return Err(error);
    }
    let release = frame
        .release_fence
        .filter(|release| release.matches(target.phys, target.bytes))
        .ok_or("hair-control-render-retirement")?;
    *render_retired = true;
    if frame.completed_draws != 1 {
        let _ = ui4::cancel_frame_buffer(lease);
        return Err("hair-control-render-empty");
    }
    Ok(Some(release))
}
