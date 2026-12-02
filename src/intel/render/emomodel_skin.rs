const EMOMODEL_BIND_STRIDE: usize = 56;

#[derive(Clone, Copy)]
pub(crate) enum EmomodelSkinDrawError {
    Busy,
    Invalid,
    Failed(&'static str),
    RetirementUncertain(&'static str),
}

/// DirectRCS writes the vertex pages consumed by Render0. The mesh indices
/// and sampled color ramp are populated only when the draw is created.
pub(crate) struct EmomodelSkin {
    mesh: Option<ResidentTriangleMesh>,
    ramp: Option<ResidentSampledTexture>,
    compute: Option<crate::intel::gpgpu::EmomodelSkinGpu>,
    render_retired: bool,
}

impl EmomodelSkin {
    pub(crate) fn new(
        bind: &[u8],
        indices: &[u32],
        rgba: &[u8],
        width: u32,
        joint_count: u32,
    ) -> Result<Self, &'static str> {
        let vertex_count = bind.len() / EMOMODEL_BIND_STRIDE;
        if vertex_count == 0
            || width == 0
            || joint_count == 0
            || !bind.len().is_multiple_of(EMOMODEL_BIND_STRIDE)
            || indices.is_empty()
            || !indices.len().is_multiple_of(3)
            || indices.iter().any(|&index| index as usize >= vertex_count)
            || rgba.len() != width as usize * 4
            || rgba.as_chunks::<4>().0.iter().any(|texel| texel[3] != 255)
        {
            return Err("emomodel-skin-mesh-shape");
        }
        for vertex in bind.as_chunks::<EMOMODEL_BIND_STRIDE>().0 {
            let words = vertex.as_chunks::<4>().0;
            let weights =
                core::array::from_fn::<_, 4, _>(|index| f32::from_le_bytes(words[10 + index]));
            if words[..6]
                .iter()
                .any(|&word| !f32::from_le_bytes(word).is_finite())
                || words[6..10]
                    .iter()
                    .any(|&word| u32::from_le_bytes(word) >= joint_count)
                || !weights.iter().all(|weight| (0.0..=1.0).contains(weight))
                || (weights.iter().sum::<f32>() - 1.0).abs() > 0.001
            {
                return Err("emomodel-skin-bind-data");
            }
        }

        let mut resident = Self {
            mesh: None,
            ramp: None,
            compute: None,
            render_retired: true,
        };
        // Render0's textured state culls one winding. Store both orders once
        // to retain the ordinary indexed path's two-sided surfaces.
        let indices: Vec<_> = indices
            .as_chunks::<3>()
            .0
            .iter()
            .flat_map(|&[a, b, c]| [a, b, c, a, c, b])
            .collect();
        let mesh = resident.mesh.insert(create_resident_textured_triangle_mesh(
            &alloc::vec![[0.0; 5]; vertex_count],
            &indices,
        )?);
        resident.compute = Some(crate::intel::gpgpu::prepare_emomodel_skin(
            mesh.storage_phys,
            mesh.storage_bytes,
            bind,
            joint_count as usize,
        )?);
        resident.ramp = Some(create_resident_sampled_rgba8_texture(
            width,
            1,
            width * 4,
            0,
            rgba,
        )?);
        Ok(resident)
    }

    pub(crate) fn draw(
        &mut self,
        palette: &[u8],
        frame: &[f32; 24],
        target: crate::intel::gpgpu::GpgpuRgba8Surface,
    ) -> Result<ResidentSceneReleaseFence, EmomodelSkinDrawError> {
        use EmomodelSkinDrawError::{Busy, Failed, Invalid, RetirementUncertain};

        if !self.render_retired {
            return Err(RetirementUncertain("emomodel-skin-render-unretired"));
        }
        if !target.is_valid()
            || !resident_scene_target_extent_supported(
                target.width as usize,
                target.height as usize,
                true,
            )
            || !palette
                .as_chunks::<4>()
                .0
                .iter()
                .all(|&word| f32::from_le_bytes(word).is_finite())
            || !frame.iter().all(|value| value.is_finite())
            || !frame[20..22]
                .iter()
                .all(|value| (0.0..=1.0).contains(value))
        {
            return Err(Invalid);
        }
        let compute = self.compute.as_mut().expect("constructed skin producer");
        match compute.skin(palette, frame) {
            Ok(()) => {}
            Err("emomodel-skin-rcs-busy") => return Err(Busy),
            Err(reason @ "emomodel-skin-retirement-uncertain") => {
                return Err(RetirementUncertain(reason));
            }
            Err("emomodel-skin-frame-shape") => return Err(Invalid),
            Err(reason) => return Err(Failed(reason)),
        }

        let draw = ResidentSceneDraw {
            mesh: self.mesh.as_ref().expect("constructed skin mesh"),
            rgba: [255; 4],
            sampled_texture: self.ramp.as_ref(),
            fragment_contract: ResidentSceneFragmentContract::ClipPosition3UvTexture,
            topology: ResidentScenePrimitiveTopology::TriangleList,
            depth_flags: None,
            viewport_translation_px: [0.0; 2],
            point_width_px: 0,
            line_width_px: 0.0,
            clip_adjacency: false,
        };
        self.render_retired = false;
        let result = match render_resident_triangle_scene_frame_premultiplied_with_opaque_depth_direct_to_surface(
            core::slice::from_ref(&draw), Some([0; 4]), target, false,
        ) {
            Err("render-busy" | "render-storage-busy") => {
                self.render_retired = true;
                return Err(Busy);
            }
            Err(reason @ ("no-device" | "render-boot-not-ready" | "forcewake" | "render-map")) => {
                self.render_retired = true;
                return Err(Failed(reason));
            }
            result => result.map_err(RetirementUncertain)?,
        };
        let release = result
            .release_fence
            .filter(|release| release.matches(target.phys, target.bytes))
            .ok_or_else(|| {
                RetirementUncertain(
                    result
                        .completion_error()
                        .unwrap_or("emomodel-skin-render-release"),
                )
            })?;
        self.render_retired = true;
        if result.completed_draws != 1 {
            return Err(Failed("emomodel-skin-render-empty"));
        }
        Ok(release)
    }
}

impl Drop for EmomodelSkin {
    fn drop(&mut self) {
        let compute_retired = self.compute.take().is_none_or(|compute| compute.release());
        let mesh_released = self.render_retired
            && compute_retired
            && self
                .mesh
                .as_ref()
                .is_none_or(release_resident_triangle_mesh);
        let ramp_released = self.render_retired
            && self
                .ramp
                .as_ref()
                .is_none_or(release_resident_sampled_texture);
        if !mesh_released || !ramp_released {
            crate::log_warn!(target: "render";
                "EmoModel skin: retaining GPU backing after unproven release\n");
        }
    }
}
