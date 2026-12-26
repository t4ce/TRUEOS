//! Bounded, typed MMIO register accessors.
//!
//! Device drivers declare each register once with its exact width, byte offset,
//! and hardware access direction (`RoReg<T>`, `WoReg<T>`, `RwReg<T>`, or
//! `MmioRegArray<T, COUNT, STRIDE, A>`), then perform reads and writes through a
//! mapped [`MmioRegion`] without scattered `read_volatile`/`write_volatile`
//! calls or unchecked pointer arithmetic.

#![deny(unsafe_op_in_unsafe_fn, clippy::undocumented_unsafe_blocks)]

use core::marker::PhantomData;
use core::ptr::{NonNull, read_volatile, write_volatile};

mod sealed_value {
    pub trait Sealed {}
    impl Sealed for u8 {}
    impl Sealed for u16 {}
    impl Sealed for u32 {}
    impl Sealed for u64 {}
}

mod sealed_access {
    pub trait Sealed {}
}

/// Scalar integer width supported for single-transaction volatile MMIO access.
pub(crate) trait MmioValue: Copy + sealed_value::Sealed {}
impl<T: Copy + sealed_value::Sealed> MmioValue for T {}

/// Marker for hardware read-only registers (including read-to-clear status).
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub(crate) struct ReadOnly;

/// Marker for hardware write-only registers (doorbells, masks, command strobes).
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub(crate) struct WriteOnly;

/// Marker for hardware read/write registers.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub(crate) struct ReadWrite;

impl sealed_access::Sealed for ReadOnly {}
impl sealed_access::Sealed for WriteOnly {}
impl sealed_access::Sealed for ReadWrite {}

/// Capability marker for registers permitting volatile reads.
pub(crate) trait Readable: sealed_access::Sealed {}
impl Readable for ReadOnly {}
impl Readable for ReadWrite {}

/// Capability marker for registers permitting volatile writes.
pub(crate) trait Writable: sealed_access::Sealed {}
impl Writable for WriteOnly {}
impl Writable for ReadWrite {}

/// Typed byte-offset descriptor for a single MMIO register of width `T`.
#[derive(Debug, Eq, PartialEq)]
pub(crate) struct MmioReg<T: MmioValue, A = ReadWrite> {
    offset: usize,
    _marker: PhantomData<fn() -> (T, A)>,
}

impl<T: MmioValue, A> Copy for MmioReg<T, A> {}

impl<T: MmioValue, A> Clone for MmioReg<T, A> {
    #[inline]
    fn clone(&self) -> Self {
        *self
    }
}

impl<T: MmioValue, A> MmioReg<T, A> {
    #[inline]
    pub(crate) const fn new(offset: usize) -> Self {
        Self {
            offset,
            _marker: PhantomData,
        }
    }

    #[inline]
    pub(crate) const fn offset(self) -> usize {
        self.offset
    }
}

pub(crate) type RoReg<T> = MmioReg<T, ReadOnly>;
pub(crate) type WoReg<T> = MmioReg<T, WriteOnly>;
pub(crate) type RwReg<T> = MmioReg<T, ReadWrite>;

/// Typed descriptor for a fixed-count, fixed-stride bank of MMIO registers.
#[derive(Debug, Eq, PartialEq)]
pub(crate) struct MmioRegArray<
    T: MmioValue,
    const COUNT: usize,
    const STRIDE: usize,
    A = ReadWrite,
> {
    base_offset: usize,
    _marker: PhantomData<fn() -> (T, A)>,
}

impl<T: MmioValue, const COUNT: usize, const STRIDE: usize, A> Copy
    for MmioRegArray<T, COUNT, STRIDE, A>
{
}

impl<T: MmioValue, const COUNT: usize, const STRIDE: usize, A> Clone
    for MmioRegArray<T, COUNT, STRIDE, A>
{
    #[inline]
    fn clone(&self) -> Self {
        *self
    }
}

#[allow(dead_code)]
impl<T: MmioValue, const COUNT: usize, const STRIDE: usize, A> MmioRegArray<T, COUNT, STRIDE, A> {
    #[inline]
    pub(crate) const fn new(base_offset: usize) -> Self {
        Self {
            base_offset,
            _marker: PhantomData,
        }
    }

    /// Return the descriptor for `index`, or `None` if out of bounds.
    #[inline]
    pub(crate) const fn get(self, index: usize) -> Option<MmioReg<T, A>> {
        if index >= COUNT {
            return None;
        }
        let Some(delta) = index.checked_mul(STRIDE) else {
            return None;
        };
        let Some(offset) = self.base_offset.checked_add(delta) else {
            return None;
        };
        Some(MmioReg::new(offset))
    }

    /// Return the descriptor for `index`, panicking if `index >= COUNT`.
    #[inline]
    pub(crate) const fn reg(self, index: usize) -> MmioReg<T, A> {
        match self.get(index) {
            Some(reg) => reg,
            None => panic!("MMIO register array index out of bounds"),
        }
    }
}

/// A mapped, length-bounded uncached MMIO register window.
#[derive(Debug)]
pub(crate) struct MmioRegion {
    base: NonNull<u8>,
    len: usize,
}

// SAFETY: `MmioRegion` wraps a mapped uncached device register window that
// remains valid for the region's lifetime; drivers serialize multi-register
// sequences according to device ownership rules.
unsafe impl Send for MmioRegion {}

// SAFETY: Individual volatile register transactions are atomic at natural width;
// concurrent hardware state transitions remain synchronized by the owning driver.
unsafe impl Sync for MmioRegion {}

#[allow(dead_code)]
impl MmioRegion {
    /// Wrap an already-mapped MMIO window of `len` bytes starting at `base`.
    ///
    /// # Safety
    /// - `[base, base + len)` must remain mapped and valid for volatile MMIO
    ///   accesses for the entire lifetime of the returned [`MmioRegion`].
    /// - `(base.as_ptr() as usize) + len` must not overflow `usize`.
    #[inline]
    pub(crate) unsafe fn from_raw_parts(base: NonNull<u8>, len: usize) -> Self {
        debug_assert!((base.as_ptr() as usize).checked_add(len).is_some());
        Self { base, len }
    }

    #[inline]
    pub(crate) fn as_ptr(&self) -> *mut u8 {
        self.base.as_ptr()
    }

    #[inline]
    pub(crate) fn addr(&self) -> usize {
        self.base.as_ptr() as usize
    }

    #[inline]
    pub(crate) const fn len(&self) -> usize {
        self.len
    }

    #[inline]
    pub(crate) const fn is_empty(&self) -> bool {
        self.len == 0
    }

    #[inline]
    fn checked_reg_ptr<T: MmioValue>(&self, offset: usize) -> Option<NonNull<T>> {
        let end = offset.checked_add(core::mem::size_of::<T>())?;
        if end > self.len {
            return None;
        }
        let addr = (self.base.as_ptr() as usize).checked_add(offset)?;
        if !addr.is_multiple_of(core::mem::align_of::<T>()) {
            return None;
        }
        // SAFETY: `offset + size_of::<T>() <= self.len` and `base + offset`
        // does not wrap `usize`, so `add(offset)` stays within the mapped
        // window and preserves the provenance of `self.base`.
        let ptr = unsafe { self.base.as_ptr().add(offset).cast::<T>() };
        NonNull::new(ptr)
    }

    /// Read `reg`, returning `None` if `reg` is out of bounds or misaligned.
    #[inline]
    pub(crate) fn try_read<T: MmioValue, A: Readable>(&self, reg: MmioReg<T, A>) -> Option<T> {
        let ptr = self.checked_reg_ptr::<T>(reg.offset())?;
        // SAFETY: `checked_reg_ptr` verified natural alignment and bounds
        // within the mapped MMIO window `[self.base, self.base + self.len)`.
        Some(unsafe { read_volatile(ptr.as_ptr()) })
    }

    /// Write `value` to `reg`, returning `None` if out of bounds or misaligned.
    #[inline]
    pub(crate) fn try_write<T: MmioValue, A: Writable>(
        &self,
        reg: MmioReg<T, A>,
        value: T,
    ) -> Option<()> {
        let ptr = self.checked_reg_ptr::<T>(reg.offset())?;
        // SAFETY: `checked_reg_ptr` verified natural alignment and bounds
        // within the mapped MMIO window `[self.base, self.base + self.len)`.
        unsafe { write_volatile(ptr.as_ptr(), value) };
        Some(())
    }

    /// Read `reg`, panicking if `reg` falls outside this region or is misaligned.
    #[inline]
    #[track_caller]
    pub(crate) fn read<T: MmioValue, A: Readable>(&self, reg: MmioReg<T, A>) -> T {
        match self.try_read(reg) {
            Some(value) => value,
            None => invalid_access(reg.offset(), core::mem::size_of::<T>(), self.len),
        }
    }

    /// Write `value` to `reg`, panicking if `reg` falls outside this region or is misaligned.
    #[inline]
    #[track_caller]
    pub(crate) fn write<T: MmioValue, A: Writable>(&self, reg: MmioReg<T, A>, value: T) {
        if self.try_write(reg, value).is_none() {
            invalid_access(reg.offset(), core::mem::size_of::<T>(), self.len);
        }
    }

    /// Read-modify-write a read/write register.
    #[inline]
    #[track_caller]
    pub(crate) fn modify<T: MmioValue>(&self, reg: RwReg<T>, f: impl FnOnce(T) -> T) {
        let current = self.read(reg);
        self.write(reg, f(current));
    }
}

#[cold]
#[inline(never)]
#[track_caller]
fn invalid_access(offset: usize, width: usize, region_len: usize) -> ! {
    panic!(
        "invalid MMIO register access: offset={:#x} width={} region_len={:#x}",
        offset, width, region_len
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[repr(align(8))]
    struct Backing([u8; 64]);

    impl Backing {
        fn region(&mut self) -> MmioRegion {
            let base = NonNull::new(self.0.as_mut_ptr()).unwrap();
            // SAFETY: `self.0` is live, 8-byte aligned, and 64 bytes long for
            // the test's stack frame lifetime.
            unsafe { MmioRegion::from_raw_parts(base, self.0.len()) }
        }
    }

    #[test]
    fn typed_registers_preserve_widths_and_access_modes() {
        const CMD: RwReg<u8> = RwReg::new(0x01);
        const IMR: RwReg<u16> = RwReg::new(0x02);
        const STATUS: RoReg<u32> = RoReg::new(0x04);
        const DOORBELL: WoReg<u32> = WoReg::new(0x08);
        const CAP: RwReg<u64> = RwReg::new(0x10);

        let mut backing = Backing([0; 64]);
        backing.0[4..8].copy_from_slice(&0xCAFE_BABEu32.to_le_bytes());
        let region = backing.region();

        region.write(CMD, 0x10);
        assert_eq!(region.read(CMD), 0x10);
        region.modify(CMD, |v| v | 0x04);
        assert_eq!(region.read(CMD), 0x14);

        region.write(IMR, 0xA55A);
        assert_eq!(region.read(IMR), 0xA55A);

        assert_eq!(region.read(STATUS), 0xCAFE_BABE);

        region.write(DOORBELL, 0x1234_5678);
        assert_eq!(
            u32::from_le_bytes(backing.0[8..12].try_into().unwrap()),
            0x1234_5678
        );

        region.write(CAP, 0x0102_0304_0506_0708);
        assert_eq!(region.read(CAP), 0x0102_0304_0506_0708);
    }

    #[test]
    fn register_arrays_compute_strides_and_reject_out_of_range_indices() {
        const QUEUES: MmioRegArray<u32, 4, 8> = MmioRegArray::new(0x20);

        let mut backing = Backing([0; 64]);
        let region = backing.region();

        for i in 0..4 {
            region.write(QUEUES.reg(i), (i as u32 + 1) * 11);
        }
        assert_eq!(region.read(QUEUES.reg(0)), 11);
        assert_eq!(region.read(QUEUES.reg(3)), 44);
        assert!(QUEUES.get(4).is_none());
    }

    #[test]
    fn rejects_out_of_bounds_and_misaligned_offsets() {
        const MISALIGNED_U16: RwReg<u16> = RwReg::new(0x03);
        const MISALIGNED_U32: RwReg<u32> = RwReg::new(0x06);
        const MISALIGNED_U64: RwReg<u64> = RwReg::new(0x0C);
        const PAST_END_U32: RwReg<u32> = RwReg::new(62);
        const EXACT_END_U32: RwReg<u32> = RwReg::new(60);

        let mut backing = Backing([0; 64]);
        let region = backing.region();

        assert!(region.try_read(MISALIGNED_U16).is_none());
        assert!(region.try_write(MISALIGNED_U16, 1).is_none());
        assert!(region.try_read(MISALIGNED_U32).is_none());
        assert!(region.try_read(MISALIGNED_U64).is_none());
        assert!(region.try_read(PAST_END_U32).is_none());
        assert!(region.try_write(PAST_END_U32, 1).is_none());

        assert_eq!(region.try_write(EXACT_END_U32, 0x9988_7766), Some(()));
        assert_eq!(region.try_read(EXACT_END_U32), Some(0x9988_7766));
    }

    #[test]
    #[should_panic(expected = "invalid MMIO register access")]
    fn panics_on_out_of_bounds_read() {
        const OOB: RoReg<u32> = RoReg::new(64);
        let mut backing = Backing([0; 64]);
        let region = backing.region();
        let _ = region.read(OOB);
    }
}
