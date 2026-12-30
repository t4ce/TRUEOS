#!/usr/bin/env python3
"""Exercise the production colored-line admission and stream validation on the host."""
from pathlib import Path
import re
import subprocess
import tempfile

from ui4_contracts.source_blocks import block

ROOT = Path(__file__).resolve().parents[2]


def main():
    primary = (ROOT / "src/intel/render/primary.rs").read_text()
    broker = (ROOT / "src/gpu/vgpu.rs").read_text()
    cabi = (ROOT / "src/r/io/vgpu_cabi.rs").read_text()
    resources = (ROOT / "src/intel/render/resources.rs").read_text()
    wire = (ROOT.parent / "TRUEOS-V/src/vgpu.rs").read_text()
    constants = "\n".join(re.findall(
        r"^pub const (?:PRIMITIVE_TOPOLOGY_\w+|SHADER_PACKAGE_VOXY_HEADLESS(?:_TEXTURE)?_FNV1A64):[^;]+;",
        wire, re.M,
    ))
    topology = block(primary, "pub(crate) enum ResidentScenePrimitiveTopology {")
    topology_impl = block(primary, "impl ResidentScenePrimitiveTopology {")
    max_capacity = re.search(r"^pub\(crate\) const VOXY_HEADLESS_MAX_STREAM_CAPACITY:.*;$", resources, re.M)[0]
    stride = re.search(r"^pub\(crate\) const VOXY_HEADLESS_VERTEX_STRIDE:.*;$", resources, re.M)[0]
    camera_bytes = re.search(r"^const VOXY_HEADLESS_CAMERA_BYTES:.*;$", resources, re.M)[0]
    initial_capacity = re.search(r"^const COLORED_LINE_INITIAL_CAPACITY:.*;$", broker, re.M)[0]
    source = f"""
#![allow(dead_code)]
extern crate self as v;
pub mod vgpu {{ {constants} }}
mod intel {{
    pub fn align_up(value: usize, align: usize) -> Option<usize> {{
        value.checked_add(align - 1).map(|v| v & !(align - 1))
    }}
    pub mod shader {{ pub mod bfly_patches {{
        pub enum Geometry {{ Closed, Open, MixedFlock, FilledFlock }}
        impl Geometry {{ pub const fn control_vertices(self) -> usize {{ 4 }} }}
        pub const LAYERED_CONTROL_VERTICES: usize = 4;
        pub const LAYERED_WAKE_CONTROL_VERTICES: usize = 4;
    }} }}
    pub mod render {{
        #[derive(Copy, Clone, Debug, Eq, PartialEq)]
        {topology}
        {topology_impl}
        {max_capacity}
        {block(resources, 'pub(crate) fn voxy_headless_stream_capacity(')}
    }}
}}
use intel::render::ResidentScenePrimitiveTopology;
{max_capacity}
{stride}
{camera_bytes}
const DRAW_INDEXED_INDIRECT_BYTES: usize = 20;
{initial_capacity}
{block(broker, 'fn voxy_stream_capacity(')}
{block(resources, 'fn voxy_headless_stream_layout(')}
{block(resources, 'fn validate_voxy_headless_raw_stream_shape(')}
{block(broker, 'fn ui4_single_indexed_topology_valid(')}
{block(broker, 'fn ui4_colored_line_contract_valid(')}
{block(cabi, 'fn broker_indexed_draw_topology(')}
{block(cabi, 'mod indexed_draw_topology_tests {')}
#[test]
fn colored_line_stream_validates_shape_and_shader_contract() {{
    use ResidentScenePrimitiveTopology::{{LineList, TriangleList}};
    let mut camera = [0.0; 20];
    camera[16..].copy_from_slice(&[1.0, 1.0, 1.0, 2.0]);
    let empty = [];
    assert!(ui4_single_indexed_topology_valid(LineList, 2));
    assert!(!ui4_single_indexed_topology_valid(LineList, 3));
    assert!(validate_voxy_headless_raw_stream_shape(6, &empty, &empty, &camera, 2, LineList).is_ok());
    assert!(validate_voxy_headless_raw_stream_shape(6, &empty, &empty, &camera, 3, LineList).is_err());
    assert!(validate_voxy_headless_raw_stream_shape(6, &empty, &empty, &camera, 2, TriangleList).is_err());
    assert!(validate_voxy_headless_raw_stream_shape(6, &empty, &empty, &camera, 3, TriangleList).is_ok());
    let package = vgpu::SHADER_PACKAGE_VOXY_HEADLESS_FNV1A64;
    assert!(ui4_colored_line_contract_valid(package, 0, false, 1));
    assert!(!ui4_colored_line_contract_valid(vgpu::SHADER_PACKAGE_VOXY_HEADLESS_TEXTURE_FNV1A64, 0, false, 1));
    assert!(!ui4_colored_line_contract_valid(package, 1, false, 1));
    assert!(!ui4_colored_line_contract_valid(package, 0, true, 1));
    assert!(!ui4_colored_line_contract_valid(package, 0, false, 4));
}}
#[test]
fn line_stream_starts_above_the_observed_growth_boundary() {{
    use ResidentScenePrimitiveTopology::{{LineList, TriangleList}};
    assert_eq!(voxy_stream_capacity(0, LineList), None);
    assert_eq!(voxy_stream_capacity(2, LineList), Some(65_538));
    assert_eq!(voxy_stream_capacity(17_058, LineList), Some(65_538));
    assert_eq!(voxy_stream_capacity(18_728, LineList), Some(65_538));
    assert_eq!(voxy_stream_capacity(32_880, LineList), Some(65_538));
    assert_eq!(voxy_stream_capacity(65_536, LineList), Some(65_538));
    assert_eq!(voxy_stream_capacity(65_540, LineList), Some(131_073));
    assert_eq!(voxy_stream_capacity(600, TriangleList), Some(600));
    assert_eq!(voxy_stream_capacity(VOXY_HEADLESS_MAX_STREAM_CAPACITY + 1, LineList), None);
}}
"""
    with tempfile.TemporaryDirectory(prefix="trueos-colored-lines-") as directory:
        source_path = Path(directory) / "lines.rs"
        binary = Path(directory) / "tests"
        source_path.write_text(source)
        subprocess.run(["rustc", "--edition=2024", "--test", str(source_path), "-o", str(binary)], check=True)
        subprocess.run([str(binary)], check=True)


if __name__ == "__main__":
    main()
