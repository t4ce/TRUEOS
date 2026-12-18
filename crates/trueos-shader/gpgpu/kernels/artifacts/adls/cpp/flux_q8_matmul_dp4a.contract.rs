// @generated from ShaderBake (clang-21, llvm-spirv-21, ocloc-26.05.1); DO NOT EDIT.
// source: TRUEOS/crates/trueos-shader/gpgpu/kernels/flux_q8_matmul_dp4a.clcpp
// frontend: Clang C++ for OpenCL -> LLVM bitcode -> llvm-spirv
// backend: Intel IGC through ocloc -spirv_input
// normalized commands: [["$CLANG","--target=spir64","-x","clcpp","-cl-std=CLC++","-Wall","-Wextra","-Werror","-Wdate-time","-cl-kernel-arg-info","-fno-discard-value-names","-fno-exceptions","-fno-rtti","-emit-llvm","-c","flux_q8_matmul_dp4a.clcpp","-o","$OUT_DIR/flux_q8_matmul_dp4a.bc"],["$LLVM_SPIRV","--preserve-ocl-kernel-arg-type-metadata-through-string","$OUT_DIR/flux_q8_matmul_dp4a.bc","-o","$OUT_DIR/flux_q8_matmul_dp4a.spv"],["$OCLOC","compile","-file","$OUT_DIR/flux_q8_matmul_dp4a.spv","-spirv_input","-device","0x4680","-64","-output","flux_q8_matmul_dp4a","-out_dir","$OUT_DIR","-output_no_suffix","-gen_file"],["$OCLOC","validate","-file","$OUT_DIR/flux_q8_matmul_dp4a.bin"]]

pub(crate) const FLUX_Q8_MATMUL_DP4A_ADLS_CPP_ABI_CONTRACT: GpgpuKernelAbiContract = GpgpuKernelAbiContract {
    schema_version: GPGPU_KERNEL_ABI_SCHEMA_VERSION,
    kernel_name: "flux_q8_matmul_dp4a",
    target: GpgpuKernelTarget {
        label: "adls",
        pci_device_ids: &[0x4680],
        revision_min: 12,
        revision_max: 12,
    },
    ze_info_major: 1,
    ze_info_minor: 62,
    zebin_sha256: [
        0xc7, 0x33, 0xbc, 0xe8, 0x03, 0x48, 0xa1, 0xc6,
        0x50, 0x96, 0xbb, 0x09, 0x9a, 0xf1, 0xf6, 0x94,
        0xc0, 0xf6, 0xff, 0xf3, 0x82, 0x59, 0x58, 0xd1,
        0x8b, 0x60, 0xb7, 0x61, 0x9f, 0x18, 0x91, 0x26,
    ],
    spv_sha256: [
        0x6f, 0xc4, 0xaa, 0xb0, 0xcc, 0xd8, 0x56, 0x7a,
        0x8d, 0xf2, 0x2d, 0x29, 0x9b, 0x75, 0x1a, 0x61,
        0x2a, 0x69, 0x34, 0x10, 0xbb, 0x97, 0xb2, 0x08,
        0x98, 0x9c, 0x90, 0x8f, 0xd5, 0x99, 0x44, 0x6e,
    ],
    text_section_name: ".text.flux_q8_matmul_dp4a",
    text_section_offset: 64,
    text_section_size: 10112,
    entry_offset: 64,
    entry_size: 9944,
    simd_width: 16,
    grf_count: 128,
    scratch_bytes: 0,
    slm_bytes: 0,
    cross_thread_data_bytes: 96,
    per_thread_data_bytes: 96,
    bindings: &[
        GpgpuArtifactBinding { arg_index: 0, bti: 0 },
        GpgpuArtifactBinding { arg_index: 1, bti: 1 },
        GpgpuArtifactBinding { arg_index: 2, bti: 2 },
    ],
    implicit_payload_args: &[
        GpgpuArtifactImplicitPayloadArg { kind: GpgpuArtifactImplicitArgKind::GlobalIdOffset, offset_bytes: 0, size_bytes: 12 },
        GpgpuArtifactImplicitPayloadArg { kind: GpgpuArtifactImplicitArgKind::LocalSize, offset_bytes: 12, size_bytes: 12 },
    ],
    per_thread_payload_args: &[
        GpgpuArtifactPerThreadPayloadArg { kind: GpgpuArtifactPerThreadArgKind::LocalId, offset_bytes: 0, size_bytes: 96 },
    ],
    payload_args: &[
        GpgpuArtifactPayloadArg { arg_index: 0, kind: GpgpuArtifactArgKind::ByPointer, offset_bytes: 32, size_bytes: 8, access: GpgpuArtifactArgAccess::ReadOnly, address_mode: GpgpuArtifactAddressMode::Stateful },
        GpgpuArtifactPayloadArg { arg_index: 1, kind: GpgpuArtifactArgKind::ByPointer, offset_bytes: 40, size_bytes: 8, access: GpgpuArtifactArgAccess::ReadOnly, address_mode: GpgpuArtifactAddressMode::Stateful },
        GpgpuArtifactPayloadArg { arg_index: 2, kind: GpgpuArtifactArgKind::ByPointer, offset_bytes: 48, size_bytes: 8, access: GpgpuArtifactArgAccess::ReadWrite, address_mode: GpgpuArtifactAddressMode::Stateful },
        GpgpuArtifactPayloadArg { arg_index: 3, kind: GpgpuArtifactArgKind::ByValue, offset_bytes: 56, size_bytes: 4, access: GpgpuArtifactArgAccess::None, address_mode: GpgpuArtifactAddressMode::None },
        GpgpuArtifactPayloadArg { arg_index: 4, kind: GpgpuArtifactArgKind::ByValue, offset_bytes: 60, size_bytes: 4, access: GpgpuArtifactArgAccess::None, address_mode: GpgpuArtifactAddressMode::None },
        GpgpuArtifactPayloadArg { arg_index: 5, kind: GpgpuArtifactArgKind::ByValue, offset_bytes: 64, size_bytes: 4, access: GpgpuArtifactArgAccess::None, address_mode: GpgpuArtifactAddressMode::None },
    ],
};
