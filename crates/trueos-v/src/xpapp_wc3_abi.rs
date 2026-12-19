//! Isolated XPAPP / WC3-only 32-bit x86 guest CABI declarations.
//!
//! Kept out of `bp_abi.rs` intentionally so unrelated code does not build on
//! this narrow, WC3-specific compatibility surface.

/// WC3-private generic 32-bit execution context register state.
///
/// The symbols using this layout are only resolved from the `wc3` kernel
/// feature boundary; this declaration is kept byte-for-byte compatible with
/// the Blueprint SDK so the pack guard can reject drift.
#[repr(C)]
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct TrueosX86RegistersV1 {
    pub eax: u32,
    pub ebx: u32,
    pub ecx: u32,
    pub edx: u32,
    pub esi: u32,
    pub edi: u32,
    pub ebp: u32,
    pub esp: u32,
    pub eip: u32,
    pub eflags: u32,
    pub fs_base: u32,
}

/// Context-owned architectural debug-register state for a generic x86 guest.
///
/// This deliberately remains separate from `TrueosX86RegistersV1`: the latter
/// is an existing C ABI layout and must stay byte-for-byte stable.
#[repr(C)]
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct TrueosX86DebugRegistersV1 {
    pub dr0: u32,
    pub dr1: u32,
    pub dr2: u32,
    pub dr3: u32,
    pub dr6: u32,
    pub dr7: u32,
}

impl Default for TrueosX86DebugRegistersV1 {
    fn default() -> Self {
        Self {
            dr0: 0,
            dr1: 0,
            dr2: 0,
            dr3: 0,
            dr6: 0,
            dr7: 0x400,
        }
    }
}

/// Complete context-owned x87/SSE/AVX state for a generic x86 guest.
pub const TRUEOS_X86_EXTENDED_STATE_BYTES: usize = 832;

#[repr(C)]
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct TrueosX86ExtendedStateV1 {
    pub mask: u64,
    pub bytes: [u8; TRUEOS_X86_EXTENDED_STATE_BYTES],
}

impl Default for TrueosX86ExtendedStateV1 {
    fn default() -> Self {
        Self {
            mask: 0,
            bytes: [0; TRUEOS_X86_EXTENDED_STATE_BYTES],
        }
    }
}

#[repr(C)]
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct TrueosX86ExitV1 {
    pub kind: u32,
    pub detail: u32,
    pub qualification: u64,
    pub registers: TrueosX86RegistersV1,
}

unsafe extern "C" {
    pub fn trueos_cabi_x86_address_space_create_v1(out: *mut u64) -> i32;
    pub fn trueos_cabi_x86_address_space_destroy_v1(address_space: u64) -> i32;
    pub fn trueos_cabi_x86_address_space_map_v1(
        address_space: u64,
        guest_va: u32,
        len: u32,
        permissions: u32,
    ) -> i32;
    pub fn trueos_cabi_x86_address_space_unmap_v1(
        address_space: u64,
        guest_va: u32,
        len: u32,
    ) -> i32;
    pub fn trueos_cabi_x86_address_space_read_v1(
        address_space: u64,
        guest_va: u32,
        out: *mut u8,
        len: usize,
    ) -> isize;
    pub fn trueos_cabi_x86_address_space_write_v1(
        address_space: u64,
        guest_va: u32,
        data: *const u8,
        len: usize,
    ) -> isize;
    pub fn trueos_cabi_x86_context_create_v1(
        address_space: u64,
        registers: *const TrueosX86RegistersV1,
        out: *mut u64,
    ) -> i32;
    pub fn trueos_cabi_x86_context_destroy_v1(context: u64) -> i32;
    pub fn trueos_cabi_x86_context_registers_get_v1(
        context: u64,
        out: *mut TrueosX86RegistersV1,
    ) -> i32;
    pub fn trueos_cabi_x86_context_registers_set_v1(
        context: u64,
        registers: *const TrueosX86RegistersV1,
    ) -> i32;
    pub fn trueos_cabi_x86_context_debug_registers_get_v1(
        context: u64,
        out: *mut TrueosX86DebugRegistersV1,
    ) -> i32;
    pub fn trueos_cabi_x86_context_debug_registers_set_v1(
        context: u64,
        registers: *const TrueosX86DebugRegistersV1,
    ) -> i32;
    pub fn trueos_cabi_x86_context_extended_state_get_v1(
        context: u64,
        out: *mut TrueosX86ExtendedStateV1,
    ) -> i32;
    pub fn trueos_cabi_x86_context_extended_state_set_v1(
        context: u64,
        state: *const TrueosX86ExtendedStateV1,
    ) -> i32;
    pub fn trueos_cabi_x86_context_run_v1(context: u64, out: *mut TrueosX86ExitV1) -> i32;
    pub fn trueos_cabi_x86_context_resume_v1(context: u64, out: *mut TrueosX86ExitV1) -> i32;
    pub fn trueos_cabi_x86_context_park_v1(context: u64) -> i32;
    pub fn trueos_cabi_x86_context_cancel_v1(context: u64) -> i32;
}
