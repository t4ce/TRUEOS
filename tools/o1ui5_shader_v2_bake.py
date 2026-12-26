#!/usr/bin/env python3
"""Bake o1ui5/shaders/shingle_v2.wgsl into TRUEOS Gen12 VS/PS executable data.

The graphics compiler is an instrumented local Mesa ANV build plus its no-op
DRM shim. Naga is used only as the WGSL frontend. The emitted pipeline is
validated against the compiler-selected VS/PS state before publication.
"""

from __future__ import annotations

import argparse
import hashlib
import importlib.util
import json
import os
from pathlib import Path
import re
import shutil
import struct
import subprocess
import sys


ROOT = Path(__file__).resolve().parents[1]
WGSL = ROOT / "crates/o1ui5/shaders/shingle_v2.wgsl"
OUT = ROOT / "crates/trueos-shader/o1ui5_shingle_v2"
GENERATED = ROOT / "crates/trueos-shader/generated_o1ui5_shingle_v2.rs"
SIBLING_TOOLS = ROOT.parent / "tools"
DEFAULT_MESA = Path("/home/t4ce/Repositories/ShaderBake/build/mesa-v4")
WRAPPER = SIBLING_TOOLS / "wgsl-spv/Cargo.toml"
HELIO_BAKER = SIBLING_TOOLS / "helio-intel-bake/bake.py"
IGA64 = ROOT.parent / "ShaderBake/root/usr/bin/iga64"
IGA_LIB = ROOT.parent / "ShaderBake/root/usr/lib/x86_64-linux-gnu"


def load_module(path: Path, name: str):
    sys.dont_write_bytecode = True
    spec = importlib.util.spec_from_file_location(name, path)
    if spec is None or spec.loader is None:
        raise SystemExit(f"cannot load {path}")
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def run(command: list[str], *, env: dict[str, str] | None = None, log: Path | None = None) -> None:
    result = subprocess.run(command, env=env, text=True, stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
    if log is not None:
        log.write_text(result.stdout)
    if result.returncode:
        raise SystemExit(f"command failed ({result.returncode}): {' '.join(command)}\n{result.stdout}")


def numbers(path: Path) -> dict[str, int]:
    return {key: int(value, 0) for key, value in re.findall(r"(\w+)=(0x[0-9a-fA-F]+|\d+)", path.read_text())}


def sha256(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


def fnv1a64(data: bytes) -> int:
    digest = 0xCBF29CE484222325
    for byte in data:
        digest ^= byte
        digest = (digest * 0x100000001B3) & 0xFFFFFFFFFFFFFFFF
    return digest


def compile_wgsl(work: Path) -> tuple[Path, Path]:
    stages = []
    rustc_target = "x86_64-unknown-linux-gnu"
    for entry in ("vs_main", "fs_main"):
        output = work / f"shingle.{entry}.spv"
        subprocess.run(
            ["cargo", "+nightly-2026-07-10", "run", "-q", "--target", rustc_target,
             "--target-dir", "/tmp/trueos-wgsl-spv", "--manifest-path", str(WRAPPER),
             "--", entry, str(WGSL), str(output)],
            cwd="/tmp", check=True,
        )
        stages.append(output)
    return stages[0], stages[1]


def specialize_dumper(source: str) -> str:
    # The shader has no VF attributes: shingle and corner indexes are derived
    # from vertex_index. Remove the Helio SimpleCube vertex input entirely.
    start = source.index("    const VkVertexInputBindingDescription binding = {")
    marker = "    const VkPipelineVertexInputStateCreateInfo vertex_input = {"
    end = source.index("    };", source.index(marker)) + len("    };")
    source = source[:start] + """    const VkPipelineVertexInputStateCreateInfo vertex_input = {
        .sType = VK_STRUCTURE_TYPE_PIPELINE_VERTEX_INPUT_STATE_CREATE_INFO,
    };""" + source[end:]

    old = """    const VkDescriptorSetLayoutBinding camera_binding = {
        .binding = 0,
        .descriptorType = VK_DESCRIPTOR_TYPE_STORAGE_BUFFER,
        .descriptorCount = 1,
        .stageFlags = VK_SHADER_STAGE_VERTEX_BIT,
    };
    const VkDescriptorSetLayoutCreateInfo set_layout_info = {
        .sType = VK_STRUCTURE_TYPE_DESCRIPTOR_SET_LAYOUT_CREATE_INFO,
        .bindingCount = 1,
        .pBindings = &camera_binding,
    };"""
    new = """    const VkDescriptorSetLayoutBinding shingle_bindings[3] = {
        { .binding = 0, .descriptorType = VK_DESCRIPTOR_TYPE_STORAGE_BUFFER,
          .descriptorCount = 1, .stageFlags = VK_SHADER_STAGE_VERTEX_BIT },
        { .binding = 1, .descriptorType = VK_DESCRIPTOR_TYPE_STORAGE_BUFFER,
          .descriptorCount = 1, .stageFlags = VK_SHADER_STAGE_VERTEX_BIT },
        { .binding = 2, .descriptorType = VK_DESCRIPTOR_TYPE_STORAGE_BUFFER,
          .descriptorCount = 1, .stageFlags = VK_SHADER_STAGE_FRAGMENT_BIT },
    };
    const VkDescriptorSetLayoutCreateInfo set_layout_info = {
        .sType = VK_STRUCTURE_TYPE_DESCRIPTOR_SET_LAYOUT_CREATE_INFO,
        .bindingCount = 3,
        .pBindings = shingle_bindings,
    };"""
    if old not in source:
        raise SystemExit("dumper camera binding template drift")
    return source.replace(old, new, 1)


def emit_rust(vs: bytes, ps: bytes, vs_state: dict[str, int], ps_state: dict[str, int], digest: int) -> None:
    def words(name: str, code: bytes) -> str:
        values = struct.unpack(f"<{len(code) // 4}I", code)
        rows = []
        for i in range(0, len(values), 8):
            rows.append("    " + ", ".join(f"0x{v:08X}" for v in values[i:i + 8]) + ",")
        return f"pub(crate) static {name}: [u32; {len(values)}] = [\n" + "\n".join(rows) + "\n];\n"

    ps_simd = 16 if ps_state.get("dispatch16") else 8
    ps_start = ps_state.get("offset16", 0) if ps_simd == 16 else 0
    output = f'''// @generated by tools/o1ui5_shader_bake.py; compile-only ADL-S 8086:4680.
// Source: crates/o1ui5/shaders/shingle_v2.wgsl (fnv1a64:{digest:016X}).
// Bindings: BTI1=two-generation Shingle slab, BTI2=FrameStorage.
// No vertex buffer, index buffer, sampler, scratch, or push constants.
use super::{{
    DispatchMode, ShaderKernelMetadata, TrianglePipeline, TrianglePixelShader,
    TrianglePixelShaderMetadata, TriangleVertexShader, TriangleVertexShaderMetadata,
}};

pub(crate) const SOURCE_FNV1A64: u64 = 0x{digest:016X};
pub(crate) const VS_BINDING_TABLE_ENTRIES: u8 = {vs_state["binding_table_entries"]};
pub(crate) const VS_COMPONENT_PACKING0: u32 = 0x{vs_state["vf_packing0"]:08X};
pub(crate) const VS_USES_VERTEX_ID: bool = {str(bool(vs_state["uses_vertexid"])).lower()};
pub(crate) const VS_USES_INSTANCE_ID: bool = {str(bool(vs_state["uses_instanceid"])).lower()};
pub(crate) const PS_DISPATCH_SIMD: u8 = {ps_simd};
pub(crate) const PS_CODE_OFFSET: u32 = {ps_start};

'''
    output += words("SHINGLE_VS_CODE", vs) + "\n" + words("SHINGLE_PS_CODE", ps) + "\n"
    output += f'''pub(crate) static SHINGLE_FLOOR_PIPELINE: TrianglePipeline = TrianglePipeline {{
    vs: TriangleVertexShader {{
        code: &SHINGLE_VS_CODE,
        meta: TriangleVertexShaderMetadata {{
            kernel: ShaderKernelMetadata {{
                code_offset_bytes: 0,
                code_size_bytes: {len(vs)},
                code_alignment_bytes: 64,
                ksp_offset_bytes: 0,
                dispatch_mode: DispatchMode::Simd8,
                grf_start_register: {vs_state["dispatch_grf_start"]},
                grf_used: 128,
                push_constant_bytes: 0,
                binding_table_entry_count: {vs_state["binding_table_entries"]},
                sampler_count: 0,
            }},
            max_threads: {vs_state["max_threads"]},
            urb_entry_output_length: {vs_state["urb_entry_64b"]},
        }},
    }},
    ps: TrianglePixelShader {{
        code: &SHINGLE_PS_CODE,
        meta: TrianglePixelShaderMetadata {{
            kernel: ShaderKernelMetadata {{
                code_offset_bytes: {(len(vs) + 63) & ~63},
                code_size_bytes: {len(ps)},
                code_alignment_bytes: 64,
                ksp_offset_bytes: 0,
                dispatch_mode: DispatchMode::Simd{ps_simd},
                grf_start_register: {ps_state.get("grf_start16", ps_state.get("grf_start8", 0))},
                grf_used: 128,
                push_constant_bytes: 0,
                binding_table_entry_count: {ps_state["binding_table_entries"]},
                sampler_count: {ps_state["sampler_count"]},
            }},
            num_varying_inputs: {ps_state["num_varying_inputs"]},
            uses_vmask: {str(bool(ps_state["uses_vmask"])).lower()},
            computed_stencil: {str(bool(ps_state["computed_stencil"])).lower()},
            persample_dispatch: false,
            computed_depth_mode: {ps_state["computed_depth_mode"]},
            flat_inputs: {ps_state["flat_inputs"]},
        }},
    }},
}};

pub(crate) fn pipeline() -> &'static TrianglePipeline {{
    &SHINGLE_FLOOR_PIPELINE
}}
'''
    GENERATED.write_text(output)
    subprocess.run(["rustfmt", "--edition", "2024", str(GENERATED)], check=True)


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--mesa-build", type=Path, default=DEFAULT_MESA)
    parser.add_argument("--work-dir", type=Path, default=ROOT / "bld/o1ui5-shader-bake")
    args = parser.parse_args()
    mesa = args.mesa_build.resolve()
    driver = mesa / "src/intel/vulkan/libvulkan_intel.so"
    shim = mesa / "src/intel/tools/libintel_noop_drm_shim.so"
    if not driver.is_file() or not shim.is_file():
        raise SystemExit("instrumented Mesa with libvulkan_intel.so and libintel_noop_drm_shim.so required")
    work = args.work_dir.resolve()
    work.mkdir(parents=True, exist_ok=True)
    baker = load_module(HELIO_BAKER, "o1ui5_helio_baker")
    baker.TRUEOS = ROOT
    baker.UPSTREAM_DUMPER = ROOT / "crates/trueos-shader/xe_lp_shader_bake/simple_triangle_dump.c"
    vs_spv, fs_spv = compile_wgsl(work)

    dumper_source = work / "pipeline_dump.c"
    baker.make_compile_only_dumper(dumper_source)
    dumper_source.write_text(specialize_dumper(dumper_source.read_text()))
    dumper = work / "pipeline_dump"
    include = SIBLING_TOOLS / "vulkan-headers/include"
    run(["cc", str(dumper_source), "-o", str(dumper), f"-I{include}", "-l:libvulkan.so.1"])

    icd = work / "adls-icd.json"
    icd.write_text(json.dumps({"file_format_version": "1.0.1", "ICD": {
        "api_version": "1.4.346", "library_path": str(driver)}}))
    capture = work / f"intel-{os.getpid()}"
    capture.mkdir()
    env = os.environ.copy()
    deps = Path("/tmp/o1ui5-mesa-build/deps")
    env.update({
        "LD_PRELOAD": str(shim), "VK_DRIVER_FILES": str(icd),
        "VK_ICD_FILENAMES": str(icd), "INTEL_STUB_GPU_DEVICE_ID": "4680",
        "TRUEOS_VK_DEVICE_ID": "0x4680", "MESA_SHADER_CACHE_DISABLE": "true",
        "TRUEOS_EXECUTABLE_DUMP_DIR": str(capture),
        "LD_LIBRARY_PATH": ":".join(filter(None, [
            str(deps / "usr/lib/x86_64-linux-gnu"),
            str(deps / "usr/lib/llvm-21/lib"),
            "/usr/lib/llvm-21/lib", os.environ.get("LD_LIBRARY_PATH", ""),
        ])),
    })
    log = work / "compile.log"
    run([str(dumper), str(vs_spv), str(fs_spv)], env=env, log=log)
    text = log.read_text()
    device, executables = baker.parse_compile_log(text)
    if device.get("device_id") != 0x4680 or "compiled_only=1" not in text:
        raise SystemExit(f"not an ADL-S compile-only capture: {device}")

    vs_state = numbers(capture / "vertex_TRUEOS_VS_state_v1.txt")
    ps_state = numbers(capture / "fragment_TRUEOS_PS_state_v1.txt")
    expected_vs = {"dispatch_grf_start": 2, "uses_vertexid": 1, "uses_instanceid": 0,
                   "binding_table_entries": 3, "sampler_count": 0}
    for key, value in expected_vs.items():
        if vs_state.get(key) != value:
            raise SystemExit(f"VS contract drift: {key}={vs_state.get(key)} expected={value}; state={vs_state}")
    if ps_state.get("sampler_count") != 0 or ps_state.get("push_bytes") != 0:
        raise SystemExit(f"unexpected PS contract: {ps_state}")

    executables = list(executables.values())
    vertex_exec = next(item for item in executables if item["stage"] == "vertex")
    fragment_execs = [item for item in executables if item["stage"] == "fragment"]
    ps16_exec = next(item for item in fragment_execs if item["simd_width"] == 16)
    ps8_exec = next((item for item in fragment_execs if item["simd_width"] == 8), ps16_exec)
    vs_size = int(vertex_exec["statistics"]["Code size"])
    vs_instructions = int(vertex_exec["statistics"]["Instructions"])
    ps16_size = int(ps16_exec["statistics"]["Code size"])
    ps8_size = int(ps8_exec["statistics"]["Code size"])
    ps16_offset = int(ps_state.get("offset16", 0)) if ps_state.get("dispatch8") else 0
    fragment_span = ps16_offset + ps16_size
    cache = (capture / "pipeline_cache.bin").read_bytes()
    vs = baker.find_cache_stage(cache, 0, vs_size, vs_instructions, trim_bounded_to_size=True)
    combined = baker.find_cache_stage(
        cache, 4, fragment_span,
        int(ps8_exec["statistics"]["Instructions"]) + int(ps16_exec["statistics"]["Instructions"]),
    )
    ps = combined[ps16_offset:ps16_offset + ps16_size]
    if not vs or not ps:
        raise SystemExit("empty native shader executable")

    decode = [str(IGA64), "-d", "-p=12p1"]
    decode_env = os.environ.copy()
    decode_env["LD_LIBRARY_PATH"] = str(IGA_LIB) + (":" + decode_env["LD_LIBRARY_PATH"] if decode_env.get("LD_LIBRARY_PATH") else "")
    for name, code in (("vs.simd8", vs), ("ps.simd16", ps)):
        binary = work / f"shingle.{name}.bin"
        decoded = None
        selected = None
        # Mesa's executable statistic may include one 8-byte cache sentinel.
        # IGA is the authoritative decoder: trim only the bounded alignment
        # trailer until the complete executable decodes through EOT.
        for trim in (0, 8, 16):
            candidate = code[:len(code) - trim]
            binary.write_bytes(candidate)
            result = subprocess.run(decode + [str(binary)], env=decode_env, capture_output=True, text=True)
            if result.returncode == 0 and "EOT" in result.stdout:
                decoded = result.stdout
                selected = candidate
                break
        if decoded is None or selected is None:
            raise SystemExit(f"{name}: executable does not decode through EOT")
        if name == "vs.simd8":
            vs = selected
        else:
            ps = selected
        (work / f"shingle.{name}.iga.txt").write_text(decoded)

    OUT.mkdir(parents=True, exist_ok=True)
    for name in ("vs.simd8.bin", "ps.simd16.bin", "vs.simd8.iga.txt", "ps.simd16.iga.txt"):
        source = work / ("shingle." + name)
        shutil.copy2(source, OUT / name)
    for path in capture.iterdir():
        if path.suffix == ".txt":
            shutil.copy2(path, OUT / path.name)
    shutil.copy2(log, OUT / "compile.log")
    digest = fnv1a64(WGSL.read_bytes())
    metadata = {
        "schema": 1, "contract": "o1ui5-shingle-floor-v1", "device": device,
        "backend": "instrumented-mesa-anv-noop-drm-compile-only",
        "wgsl_sha256": sha256(WGSL.read_bytes()), "wgsl_fnv1a64": f"{digest:016x}",
        "vs": vs_state, "ps": ps_state, "vs_bytes": len(vs), "ps_bytes": len(ps),
        "vs_sha256": sha256(vs), "ps_sha256": sha256(ps),
        "vertex_inputs": [], "bindings": [
            {"group": 0, "binding": 0, "type": "read-only-storage-buffer", "hardware_bti": 1, "role": "shingle-slab"},
            {"group": 0, "binding": 1, "type": "read-only-storage-buffer", "hardware_bti": 2, "role": "frame-storage"},
            {"type": "render-target", "hardware_bti": 0}],
        "compile_only": True, "baremetal_verified": False,
        "compiler_executables": executables,
    }
    (OUT / "metadata.json").write_text(json.dumps(metadata, indent=2, sort_keys=True) + "\n")
    emit_rust(vs, ps, vs_state, ps_state, digest)
    print(json.dumps(metadata, indent=2, sort_keys=True))


if __name__ == "__main__":
    main()
