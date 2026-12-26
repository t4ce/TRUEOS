#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub(crate) enum DispatchMode {
    Simd8,
    Simd16,
    Simd32,
}

#[derive(Copy, Clone, Debug)]
pub(crate) struct ShaderKernelMetadata {
    pub(crate) code_offset_bytes: u32,
    pub(crate) code_size_bytes: u32,
    pub(crate) code_alignment_bytes: u32,
    pub(crate) ksp_offset_bytes: u32,
    pub(crate) dispatch_mode: DispatchMode,
    pub(crate) grf_start_register: u8,
    pub(crate) grf_used: u8,
    pub(crate) push_constant_bytes: u16,
    pub(crate) binding_table_entry_count: u8,
    pub(crate) sampler_count: u8,
}

#[derive(Copy, Clone, Debug)]
pub(crate) struct TriangleVertexShaderMetadata {
    pub(crate) kernel: ShaderKernelMetadata,
    pub(crate) max_threads: u16,
    pub(crate) urb_entry_output_length: u8,
}

#[derive(Copy, Clone, Debug)]
pub(crate) struct TrianglePixelShaderMetadata {
    pub(crate) kernel: ShaderKernelMetadata,
    pub(crate) num_varying_inputs: u8,
    pub(crate) uses_vmask: bool,
    pub(crate) computed_stencil: bool,
    pub(crate) persample_dispatch: bool,
    pub(crate) computed_depth_mode: u8,
    pub(crate) flat_inputs: u32,
}

#[derive(Copy, Clone, Debug)]
pub(crate) struct TriangleVertexShader {
    pub(crate) meta: TriangleVertexShaderMetadata,
    pub(crate) code: &'static [u32],
}

#[derive(Copy, Clone, Debug)]
pub(crate) struct TrianglePixelShader {
    pub(crate) meta: TrianglePixelShaderMetadata,
    pub(crate) code: &'static [u32],
}

#[derive(Copy, Clone, Debug)]
pub(crate) struct AdjacencyGeometryShaderMetadata {
    pub(crate) kernel: ShaderKernelMetadata,
    pub(crate) max_threads: u16,
    pub(crate) expected_vertex_count: u8,
    pub(crate) output_topology: u8,
    pub(crate) output_vertex_size: u8,
    pub(crate) control_data_header_size: u8,
    pub(crate) static_output_vertex_count: u8,
    pub(crate) urb_entry_size: u8,
    pub(crate) urb_start: u8,
    pub(crate) urb_entries: u16,
    pub(crate) sf_deref_block_size: u8,
}

#[derive(Copy, Clone, Debug)]
pub(crate) struct AdjacencyGeometryShader {
    pub(crate) meta: AdjacencyGeometryShaderMetadata,
    pub(crate) code: &'static [u32],
}

#[derive(Copy, Clone, Debug)]
pub(crate) struct TrianglePipeline {
    pub(crate) vs: TriangleVertexShader,
    pub(crate) ps: TrianglePixelShader,
}

#[path = "../../crates/trueos-shader/generated_patch_cube.rs"]
pub(crate) mod patch_cube;
const _: () = assert!(patch_cube::CONTRACT_VERSION == 11);

#[path = "../../crates/trueos-shader/generated_microfont_mask.rs"]
mod generated_microfont_mask;
pub(crate) use generated_microfont_mask::{microfont_mask_pipeline, MICROFONT_MASK_VS_PUSH_START_BYTES, MICROFONT_MASK_VS_PUSH_GRFS};


pub(crate) fn patch_cube_upload_layout(
    after: usize,
    capacity: usize,
) -> Result<([usize; 2], usize), &'static str> {
    tessellation_upload_layout(
        after,
        capacity,
        patch_cube::tess_control().len() * 4,
        patch_cube::tess_eval().len() * 4,
    )
}

pub(crate) fn tessellation_upload_layout(
    after: usize,
    capacity: usize,
    hs_bytes: usize,
    ds_bytes: usize,
) -> Result<([usize; 2], usize), &'static str> {
    let hs = after.checked_add(63).ok_or("tess-code-align")? & !63;
    let hs_end = hs.checked_add(hs_bytes).ok_or("tess-code-size")?;
    let ds = hs_end.checked_add(63).ok_or("tess-code-align")? & !63;
    let end = ds.checked_add(ds_bytes).ok_or("tess-code-size")?;
    // The state writer starts on a fresh page; reserve its descriptor page.
    let state = end.checked_add(4095).ok_or("tess-state-align")? & !4095;
    if state.checked_add(4096).is_none_or(|limit| limit > capacity) {
        return Err("tess-code-and-state-capacity");
    }
    Ok(([hs, ds], end))
}

/// Complete stage state, including explicit disable packets on ordinary draws.
pub(crate) fn tessellation_stage_packets(ksp: Option<[u32; 2]>) -> Result<[u32; 25], &'static str> {
    let mut words = [0; 25];
    words[0] = 0x781b0007;
    words[9] = 0x781c0003;
    words[14] = 0x781d0009;
    if let Some(ksp) = ksp {
        return relocate_tessellation_stage_packets(
            patch_cube::HS_PACKET,
            patch_cube::TE_PACKET,
            patch_cube::DS_PACKET,
            ksp,
        );
    }
    Ok(words)
}

fn relocate_tessellation_stage_packets(
    hs: [u32; 9],
    te: [u32; 5],
    ds: [u32; 11],
    [hs_ksp, ds_ksp]: [u32; 2],
) -> Result<[u32; 25], &'static str> {
    if hs_ksp == 0 || ds_ksp == 0 || (hs_ksp | ds_ksp) & 63 != 0 {
        return Err("tessellation-ksp-alignment");
    }
    let mut words = [0; 25];
    words[..9].copy_from_slice(&hs);
    words[9..14].copy_from_slice(&te);
    words[14..].copy_from_slice(&ds);
    words[3] = hs_ksp;
    words[15] = ds_ksp;
    Ok(words)
}

#[cfg(test)]
#[path = "patch_cube_tests.rs"]
mod patch_cube_tests;


#[path = "../../crates/trueos-shader/generated_adjacency_gs.rs"]
mod generated_adjacency_gs;
#[path = "../../crates/trueos-shader/generated_clip_position3_uv_texture.rs"]
mod generated_clip_position3_uv_texture;
// Picasso and the clip-position pipeline use the same sampled fragment ISA.
pub(crate) const SAMPLED_TEXTURE_PS_SIMD16_CODE: &[u32] =
    &generated_clip_position3_uv_texture::SAMPLED_TEXTURE_PS_SIMD16_CODE;
#[path = "../../crates/trueos-shader/generated_triangle.rs"]
mod generated_triangle;
#[path = "../../crates/trueos-shader/generated_o1ui5_shingle.rs"]
mod generated_o1ui5_shingle;
#[path = "../../crates/trueos-shader/generated_o1ui5_shingle_v2.rs"]
mod generated_o1ui5_shingle_v2;
#[path = "../../picasso/picasso-retained-pbr-forward/pipeline.rs"]
pub(crate) mod picasso_retained_pbr;
#[path = "../../picasso/maxpix-tornado/pipeline.rs"]
pub(crate) mod maxpix_tornado;
#[cfg(test)]
#[path = "maxpix_tests.rs"]
mod maxpix_tests;

#[path = "bfly_patches.rs"]
pub(crate) mod bfly_patches;
pub(crate) use bfly_patches::{
    pipeline as bfly_patches_pipeline, supports_physical_device as bfly_patches_supports_physical_device,
};

pub(crate) fn line_adjacency_geometry_shader() -> &'static AdjacencyGeometryShader {
    generated_adjacency_gs::line_adjacency_geometry_shader()
}

pub(crate) fn triangle_adjacency_geometry_shader() -> &'static AdjacencyGeometryShader {
    generated_adjacency_gs::triangle_adjacency_geometry_shader()
}

pub(crate) fn adjacency_geometry_shader_capture_note() -> &'static str {
    generated_adjacency_gs::ADJACENCY_GS_CAPTURE_NOTE
}

pub(crate) const TRIANGLE_VERTEX_SOURCE_PATH: &str =
    "crates/trueos-shader/generated_triangle.rs:TRIANGLE_VS_CODE";
pub(crate) const TRIANGLE_FRAGMENT_SOURCE_PATH: &str =
    "crates/trueos-shader/generated_triangle.rs:TRIANGLE_PS_CODE";
pub(crate) const TRIANGLE_VERTEX_COMPONENTS: usize = 3;
pub(crate) const TRIANGLE_VERTEX_STRIDE_BYTES: usize =
    TRIANGLE_VERTEX_COMPONENTS * core::mem::size_of::<f32>();

pub(crate) fn triangle_pipeline() -> &'static TrianglePipeline {
    generated_triangle::triangle_pipeline()
}

/// Offline-baked, owner-scoped shingle-floor grant. The source digest must
/// match the Blueprint ABI crate byte-for-byte before the package is usable.
pub(crate) fn o1ui5_shingle_pipeline() -> &'static TrianglePipeline {
    const _: () = assert!(
        generated_o1ui5_shingle::SOURCE_FNV1A64 == o1ui5::SHINGLE_WGSL_FNV1A64
    );
    const _: () = assert!(generated_o1ui5_shingle::VS_USES_VERTEX_ID);
    const _: () = assert!(!generated_o1ui5_shingle::VS_USES_INSTANCE_ID);
    const _: () = assert!(generated_o1ui5_shingle::VS_COMPONENT_PACKING0 == 0xF);
    const _: () = assert!(generated_o1ui5_shingle::VS_BINDING_TABLE_ENTRIES == 3);
    generated_o1ui5_shingle::pipeline()
}

/// Offline-baked V2 shingle floor with the linear RGBA8 page-atlas path.
pub(crate) fn o1ui5_shingle_v2_pipeline() -> &'static TrianglePipeline {
    const _: () = assert!(
        generated_o1ui5_shingle_v2::SOURCE_FNV1A64 == o1ui5::SHINGLE_V2_WGSL_FNV1A64
    );
    const _: () = assert!(generated_o1ui5_shingle_v2::VS_USES_VERTEX_ID);
    const _: () = assert!(!generated_o1ui5_shingle_v2::VS_USES_INSTANCE_ID);
    const _: () = assert!(generated_o1ui5_shingle_v2::VS_BINDING_TABLE_ENTRIES == 3);
    generated_o1ui5_shingle_v2::pipeline()
}

pub(crate) fn triangle_pipeline_simd16() -> &'static TrianglePipeline {
    generated_triangle::triangle_pipeline_simd16()
}

pub(crate) fn clip_position3_uv_texture_pipeline() -> &'static TrianglePipeline {
    generated_clip_position3_uv_texture::clip_position3_uv_texture_pipeline()
}

pub(crate) fn picasso_retained_pbr_pipeline() -> &'static TrianglePipeline {
    picasso_retained_pbr::pipeline()
}

pub(crate) fn triangle_pipeline_ps_eot() -> &'static TrianglePipeline {
    generated_triangle::triangle_pipeline_ps_eot()
}

pub(crate) fn triangle_pipeline_push_color() -> &'static TrianglePipeline {
    generated_triangle::triangle_pipeline_push_color()
}

pub(crate) fn triangle_pipeline_push_color_simd16() -> &'static TrianglePipeline {
    generated_triangle::triangle_pipeline_push_color_simd16()
}

pub(crate) fn triangle_pipeline_is_placeholder() -> bool {
    false
}

pub(crate) fn triangle_pipeline_note() -> &'static str {
    generated_triangle::TRIANGLE_PIPELINE_NOTE
}

pub(crate) fn triangle_pipeline_simd16_note() -> &'static str {
    generated_triangle::TRIANGLE_PIPELINE_SIMD16_NOTE
}

pub(crate) fn triangle_pipeline_ps_eot_note() -> &'static str {
    generated_triangle::TRIANGLE_PIPELINE_PS_EOT_NOTE
}

pub(crate) fn triangle_pipeline_push_color_note() -> &'static str {
    generated_triangle::TRIANGLE_PIPELINE_PUSH_COLOR_NOTE
}


#[path = "../../crates/trueos-shader/generated_wc3_fixed.rs"]
mod generated_wc3_fixed;
pub(crate) fn wc3_fixed_pipeline() -> &'static TrianglePipeline {
    generated_wc3_fixed::wc3_fixed_pipeline()
}

#[path = "../../crates/trueos-shader/generated_voxy_headless_tgl.rs"]
mod voxy_headless_tgl;
const _: () = assert!(voxy_headless_tgl::SOURCE_FNV1A64 == 0x2EAA72CFCA1B1C77);
pub(crate) fn voxy_headless_pipeline() -> &'static TrianglePipeline { voxy_headless_tgl::pipeline() }

// A sealed composition of two existing native programs, not a new compiler
// output: Voxy's unchanged world-camera VS exports its second float4 at VUE
// slot 2; the Picasso/clip-UV PS samples its first two perspective components.
// The PS must follow the larger Voxy VS at the next 64-byte code boundary.
pub(crate) fn voxy_headless_texture_pipeline() -> &'static TrianglePipeline {
    static PIPELINE: spin::Once<TrianglePipeline> = spin::Once::new();
    if !crate::gpu::app_shaders::present(1) { return voxy_headless_tgl::pipeline(); }
    PIPELINE.call_once(|| {
        let mut pipeline = *voxy_headless_tgl::pipeline();
        pipeline.ps = generated_clip_position3_uv_texture::clip_position3_uv_texture_pipeline().ps;
        pipeline.ps.meta.kernel.code_offset_bytes = 576;
        pipeline
    })
}

/// The reused sampled PS was compiled for ADL-S, not Tiger Lake.
pub(crate) fn voxy_headless_texture_supports_physical_device(vendor: u16, device: u16, revision: u8) -> bool {
    (vendor, device, revision) == (0x8086, 0x4680, 0x0C)
}

/// Compiler-validated devices, sealed to the deployed physical revisions.
pub(crate) fn voxy_headless_supports_physical_device(vendor: u16, device: u16, revision: u8) -> bool {
    voxy_headless_tgl::PHYSICAL_TARGETS.contains(&(vendor, device, revision))
}

#[cfg(test)]
#[path = "voxy_headless_tests.rs"]
mod voxy_headless_tests;

// Keep this exact figure pair separate from the headless float4 contract.
#[path = "../../crates/trueos-shader/generated_voxy_figure_gen12.rs"]
mod voxy_figure_gen12;
const _: () = assert!(voxy_figure_gen12::PACKAGE_FNV1A64 == v::vgpu::SHADER_PACKAGE_VOXY_FIGURE_FNV1A64);
/// Select the original figure pair for native command construction.
pub(crate) fn voxy_figure_pipeline() -> Result<&'static TrianglePipeline, &'static str> {
    if !crate::intel::voxy_figure_target_active() {
        return Err("voxy-figure-target");
    }
    Ok(voxy_figure_gen12::pipeline())
}

pub(crate) fn voxy_figure_supports_physical_device(vendor: u16, device: u16, revision: u8) -> bool {
    voxy_figure_gen12::supports(vendor, device, revision)
}

#[path = "../../crates/trueos-shader/generated_voxy_flat_cloud.rs"]
mod voxy_flat_cloud;
const _: () = assert!(voxy_flat_cloud::PACKAGE == v::vgpu::SHADER_PACKAGE_VOXY_FLAT_CLOUD_FNV1A64);
pub(crate) fn voxy_flat_cloud_pipeline() -> Result<&'static TrianglePipeline, &'static str> {
    if !crate::intel::voxy_headless_texture_target_active() {
        return Err("voxy-flat-cloud-target");
    }
    Ok(voxy_flat_cloud::pipeline())
}
