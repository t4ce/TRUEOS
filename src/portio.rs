//! Low-level x86-64 I/O port instructions.

#![deny(unsafe_op_in_unsafe_fn, clippy::undocumented_unsafe_blocks)]

/// Read an 8-bit value from x86 I/O `port`.
///
/// # Safety
/// Caller must run with I/O privilege for `port` and serialize access to any
/// stateful hardware register behind `port`.
#[inline(always)]
pub(crate) unsafe fn inb(port: u16) -> u8 {
    let mut value: u8;
    // SAFETY: Caller upholds port ownership and privilege for an 8-bit port read.
    unsafe {
        core::arch::asm!(
            "in al, dx",
            out("al") value,
            in("dx") port,
            options(nomem, nostack, preserves_flags)
        );
    }
    value
}

/// Read a 16-bit value from x86 I/O `port`.
///
/// # Safety
/// Caller must run with I/O privilege for `port` and serialize access to any
/// stateful hardware register behind `port`.
#[inline(always)]
pub(crate) unsafe fn inw(port: u16) -> u16 {
    let mut value: u16;
    // SAFETY: Caller upholds port ownership and privilege for a 16-bit port read.
    unsafe {
        core::arch::asm!(
            "in ax, dx",
            out("ax") value,
            in("dx") port,
            options(nomem, nostack, preserves_flags)
        );
    }
    value
}

/// Read a 32-bit value from x86 I/O `port`.
///
/// # Safety
/// Caller must run with I/O privilege for `port` and serialize access to any
/// stateful hardware register behind `port`.
#[inline(always)]
pub(crate) unsafe fn inl(port: u16) -> u32 {
    let mut value: u32;
    // SAFETY: Caller upholds port ownership and privilege for a 32-bit port read.
    unsafe {
        core::arch::asm!(
            "in eax, dx",
            out("eax") value,
            in("dx") port,
            options(nomem, nostack, preserves_flags)
        );
    }
    value
}

/// Write an 8-bit value to x86 I/O `port`.
///
/// # Safety
/// Caller must run with I/O privilege for `port` and ensure `val` is a valid
/// command/data byte for the target device register.
#[inline(always)]
pub(crate) unsafe fn outb(port: u16, val: u8) {
    // SAFETY: Caller upholds port ownership and privilege for an 8-bit port write.
    unsafe {
        core::arch::asm!(
            "out dx, al",
            in("dx") port,
            in("al") val,
            options(nomem, nostack, preserves_flags)
        );
    }
}

/// Write a 16-bit value to x86 I/O `port`.
///
/// # Safety
/// Caller must run with I/O privilege for `port` and ensure `val` is valid for
/// the target device register.
#[inline(always)]
pub(crate) unsafe fn outw(port: u16, val: u16) {
    // SAFETY: Caller upholds port ownership and privilege for a 16-bit port write.
    unsafe {
        core::arch::asm!(
            "out dx, ax",
            in("dx") port,
            in("ax") val,
            options(nomem, nostack, preserves_flags)
        );
    }
}

/// Write a 32-bit value to x86 I/O `port`.
///
/// # Safety
/// Caller must run with I/O privilege for `port` and ensure `val` is valid for
/// the target device register.
#[inline(always)]
pub(crate) unsafe fn outl(port: u16, val: u32) {
    // SAFETY: Caller upholds port ownership and privilege for a 32-bit port write.
    unsafe {
        core::arch::asm!(
            "out dx, eax",
            in("dx") port,
            in("eax") val,
            options(nomem, nostack, preserves_flags)
        );
    }
}
