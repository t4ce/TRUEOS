//! Kernel-internal virtual memory reservation and demand-backing primitives.
//!
//! Provides the four plain x86-64 CPU paging operations matching `odinc`'s
//! virtual memory contract: `reserve`, `commit`, `decommit`, and `release`.
//!
//! Dedicated PML4 slot 507 (`0xFFFF_FD80_0000_0000..0xFFFF_FE00_0000_0000`,
//! 512 GiB) is kept separate from guarded VM thread stacks (slot 508) and
//! MMIO mappings (slot 510).
//!
//! Until TRUEOS provides synchronous remote TLB invalidation across SMP
//! carriers:
//! - Retired virtual address ranges are never reused (`release` is monotonic).
//! - Callers of `decommit` must ensure no remote CPU holds live references to
//!   decommitted pages.
//! - Transitions from not-present to present (`commit`) require no remote TLB
//!   shootdown because x86-64 does not cache non-present paging entries.

use alloc::vec::Vec;
use core::{
    ptr::NonNull,
    sync::atomic::{AtomicBool, AtomicU64, Ordering},
};
use spin::Mutex;

use x86_64::{
    PhysAddr, VirtAddr,
    registers::control::Cr3,
    structures::paging::{
        FrameAllocator, Mapper, Page, PageSize, PageTableFlags, PhysFrame, Size4KiB, Translate,
        mapper::MapToError,
    },
};

const PAGE_SIZE: usize = Size4KiB::SIZE as usize;
const PAGE_SIZE_U64: u64 = Size4KiB::SIZE;
const MIN_LOW_PHYS: u64 = 0x0010_0000;
const HIGH_MEM_BASE: u64 = 0x1_0000_0000;

/// Canonical base of the dedicated kernel `vmem` arena (PML4 slot 507).
pub(crate) const VMEM_VIRT_BASE: u64 = 0xFFFF_FD80_0000_0000;
/// Exclusive upper bound of the dedicated kernel `vmem` arena (512 GiB).
pub(crate) const VMEM_VIRT_LIMIT: u64 = 0xFFFF_FE00_0000_0000;
/// PML4 index owning `VMEM_VIRT_BASE..VMEM_VIRT_LIMIT`.
pub(crate) const VMEM_PML4_SLOT: usize = ((VMEM_VIRT_BASE >> 39) & 0x1ff) as usize;

const _: () = assert!(VMEM_PML4_SLOT == 507);
const _: () = assert!(VMEM_PML4_SLOT != crate::pci::mmio::MMIO_PML4_SLOT);
const _: () = assert!(VMEM_PML4_SLOT != ((0xFFFF_FE00_0000_0000u64 >> 39) & 0x1ff) as usize);

const PT_PRESENT: u64 = 1 << 0;
const PT_WRITABLE: u64 = 1 << 1;

static VMEM_READY: AtomicBool = AtomicBool::new(false);
static VMEM_NEXT_VIRT: AtomicU64 = AtomicU64::new(VMEM_VIRT_BASE);
static RAW_RESERVATIONS: Mutex<Vec<VmemReservation>> = Mutex::new(Vec::new());

static RESERVED_BYTES: AtomicU64 = AtomicU64::new(0);
static COMMITTED_PAGES: AtomicU64 = AtomicU64::new(0);
static COMMIT_OPS: AtomicU64 = AtomicU64::new(0);
static DECOMMIT_OPS: AtomicU64 = AtomicU64::new(0);
static RELEASE_OPS: AtomicU64 = AtomicU64::new(0);

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum VmemError {
    NotInitialized,
    InvalidArgs,
    OutOfVirtualSpace,
    OutOfMemory,
    AlreadyCommitted,
    AddressConflict,
    InvalidPointer,
}

#[derive(Debug)]
pub struct VmemReservation {
    base: u64,
    len: usize,
}

impl VmemReservation {
    #[inline]
    pub fn base(&self) -> u64 {
        self.base
    }

    #[inline]
    pub fn as_ptr(&self) -> NonNull<u8> {
        // SAFETY: `reserve` only hands out non-zero canonical addresses within
        // `VMEM_VIRT_BASE..VMEM_VIRT_LIMIT`.
        unsafe { NonNull::new_unchecked(self.base as *mut u8) }
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.len
    }
}

#[derive(Copy, Clone, Debug, Default)]
pub struct VmemStats {
    pub reserved_bytes: u64,
    pub committed_pages: u64,
    pub commit_ops: u64,
    pub decommit_ops: u64,
    pub release_ops: u64,
}

pub fn stats() -> VmemStats {
    VmemStats {
        reserved_bytes: RESERVED_BYTES.load(Ordering::Relaxed),
        committed_pages: COMMITTED_PAGES.load(Ordering::Relaxed),
        commit_ops: COMMIT_OPS.load(Ordering::Relaxed),
        decommit_ops: DECOMMIT_OPS.load(Ordering::Relaxed),
        release_ops: RELEASE_OPS.load(Ordering::Relaxed),
    }
}

/// Pre-install the root PML4 entry for `VMEM_PML4_SLOT` before SMP threads or
/// `CarrierAddressSpace` overlays copy the root table.
///
/// Sharing the single PDPT frame ensures every carrier address space sees all
/// subsequent `commit` mappings automatically.
pub fn init() {
    let Some(hhdm) = crate::limine::hhdm_offset() else {
        crate::log!("vmem: no HHDM, cannot init\n");
        return;
    };

    let result = crate::pci::mmio::with_page_table_lock(|| {
        let (root_frame, _) = Cr3::read();
        let root_phys = root_frame.start_address().as_u64();
        let root_ptr = hhdm.checked_add(root_phys).ok_or(VmemError::InvalidPointer)? as *mut [u64; 512];
        if root_ptr.is_null() {
            return Err(VmemError::InvalidPointer);
        }
        // SAFETY: `PAGING_LOCK` serializes root PML4 updates and `hhdm` maps
        // all physical frames linearly.
        let entry = unsafe { core::ptr::addr_of_mut!((*root_ptr)[VMEM_PML4_SLOT]) };
        let current = unsafe { core::ptr::read_volatile(entry) };
        if current & PT_PRESENT != 0 {
            return Ok(());
        }
        let pdpt_phys = alloc_zeroed_high_first_frame().ok_or(VmemError::OutOfMemory)?;
        unsafe {
            core::ptr::write_volatile(entry, pdpt_phys | PT_PRESENT | PT_WRITABLE);
        }
        Ok(())
    });

    match result {
        Ok(()) => {
            VMEM_READY.store(true, Ordering::Release);
            if crate::log_os::flags::BOOT_INFO_LOGS {
                crate::log!(
                    "vmem: PML4 slot {} active base=0x{:X} limit=0x{:X}\n",
                    VMEM_PML4_SLOT,
                    VMEM_VIRT_BASE,
                    VMEM_VIRT_LIMIT
                );
            }
        }
        Err(err) => {
            crate::log!("vmem: init failed: {:?}\n", err);
        }
    }
}

/// Reserve a contiguous virtual address window without allocating physical RAM
/// or touching page tables.
pub fn reserve(size: usize) -> Result<VmemReservation, VmemError> {
    if !VMEM_READY.load(Ordering::Acquire) {
        return Err(VmemError::NotInitialized);
    }
    if size == 0 {
        return Err(VmemError::InvalidArgs);
    }
    let aligned = align_up_page(size).ok_or(VmemError::InvalidArgs)?;
    let span = u64::try_from(aligned).map_err(|_| VmemError::InvalidArgs)?;
    let base = VMEM_NEXT_VIRT
        .try_update(Ordering::AcqRel, Ordering::Acquire, |next| {
            next.checked_add(span).filter(|end| *end <= VMEM_VIRT_LIMIT)
        })
        .map_err(|_| VmemError::OutOfVirtualSpace)?;
    RESERVED_BYTES.fetch_add(span, Ordering::Relaxed);
    Ok(VmemReservation { base, len: aligned })
}

/// Back `[offset, offset + len)` inside `res` with zeroed physical pages mapped
/// `PRESENT | WRITABLE | NO_EXECUTE`.
///
/// Fails with `AlreadyCommitted` if any page in the requested subrange is
/// already mapped. Fails atomically: partial mappings and physical allocations
/// are rolled back on error.
pub fn commit(res: &VmemReservation, offset: usize, len: usize) -> Result<NonNull<u8>, VmemError> {
    if !VMEM_READY.load(Ordering::Acquire) {
        return Err(VmemError::NotInitialized);
    }
    let va_start = validate_subrange(res.base, res.len, offset, len)?;
    let hhdm = crate::limine::hhdm_offset().ok_or(VmemError::NotInitialized)?;
    let page_count = len / PAGE_SIZE;

    let mut backing = Vec::<u64>::new();
    backing.try_reserve_exact(page_count).map_err(|_| VmemError::OutOfMemory)?;

    // Prefer a single contiguous high-memory allocation to reduce PMM lock
    // overhead and avoid filling MAX_PMM_REGIONS; fall back to 4 KiB frames.
    if let Some(base_phys) = alloc_high_first_range(len, PAGE_SIZE) {
        zero_phys_range(base_phys, len);
        for i in 0..page_count {
            backing.push(base_phys + i as u64 * PAGE_SIZE_U64);
        }
    } else {
        for _ in 0..page_count {
            let Some(phys) = alloc_high_first_range(PAGE_SIZE, PAGE_SIZE) else {
                free_phys_runs(&backing);
                return Err(VmemError::OutOfMemory);
            };
            zero_phys_range(phys, PAGE_SIZE);
            backing.push(phys);
        }
    }

    let map_result = crate::pci::mmio::with_page_table_lock(|| {
        let mut mapper = unsafe {
            crate::pci::mmio::active_mapper(VirtAddr::new(hhdm)).map_err(|_| VmemError::InvalidPointer)?
        };
        for i in 0..page_count {
            let va = va_start + i as u64 * PAGE_SIZE_U64;
            if mapper.translate_addr(VirtAddr::new(va)).is_some() {
                return Err(VmemError::AlreadyCommitted);
            }
        }

        let flags = PageTableFlags::PRESENT | PageTableFlags::WRITABLE | PageTableFlags::NO_EXECUTE;
        let table_flags = PageTableFlags::PRESENT | PageTableFlags::WRITABLE;
        let mut allocator = VmemTableAllocator;
        for (i, &phys) in backing.iter().enumerate() {
            let page = Page::<Size4KiB>::containing_address(VirtAddr::new(
                va_start + i as u64 * PAGE_SIZE_U64,
            ));
            let frame = PhysFrame::containing_address(PhysAddr::new(phys));
            let mapped = unsafe {
                mapper.map_to_with_table_flags(page, frame, flags, table_flags, &mut allocator)
            };
            match mapped {
                // Not-present -> present does not require a TLB shootdown.
                Ok(flush) => flush.ignore(),
                Err(error) => {
                    for prev in 0..i {
                        let page = Page::<Size4KiB>::containing_address(VirtAddr::new(
                            va_start + prev as u64 * PAGE_SIZE_U64,
                        ));
                        let (frame, _, flush) = mapper
                            .unmap(page)
                            .expect("vmem commit rollback mapping vanished");
                        assert_eq!(frame.start_address().as_u64(), backing[prev]);
                        flush.flush();
                    }
                    return Err(match error {
                        MapToError::FrameAllocationFailed => VmemError::OutOfMemory,
                        MapToError::PageAlreadyMapped(_) | MapToError::ParentEntryHugePage => {
                            VmemError::AddressConflict
                        }
                    });
                }
            }
        }
        Ok(())
    });

    if let Err(err) = map_result {
        free_phys_runs(&backing);
        return Err(err);
    }

    COMMITTED_PAGES.fetch_add(page_count as u64, Ordering::Relaxed);
    COMMIT_OPS.fetch_add(1, Ordering::Relaxed);
    NonNull::new(va_start as *mut u8).ok_or(VmemError::InvalidPointer)
}

/// Unmap and return physical backing for any committed pages in
/// `[offset, offset + len)` inside `res`. Absent pages are skipped so callers
/// may decommit sparse ranges idempotently.
///
/// Without synchronous remote TLB shootdown, callers must ensure no remote CPU
/// holds live references to the decommitted pages.
pub fn decommit(res: &VmemReservation, offset: usize, len: usize) -> Result<usize, VmemError> {
    if !VMEM_READY.load(Ordering::Acquire) {
        return Err(VmemError::NotInitialized);
    }
    let va_start = validate_subrange(res.base, res.len, offset, len)?;
    let hhdm = crate::limine::hhdm_offset().ok_or(VmemError::NotInitialized)?;
    let page_count = len / PAGE_SIZE;

    let mut freed_pages = 0usize;
    let mut run_start = 0u64;
    let mut run_len = 0usize;

    let unmap_result = crate::pci::mmio::with_page_table_lock(|| {
        let mut mapper = unsafe {
            crate::pci::mmio::active_mapper(VirtAddr::new(hhdm)).map_err(|_| VmemError::InvalidPointer)?
        };
        for i in 0..page_count {
            let va = va_start + i as u64 * PAGE_SIZE_U64;
            let page = Page::<Size4KiB>::containing_address(VirtAddr::new(va));
            let Ok((frame, _, flush)) = mapper.unmap(page) else {
                continue;
            };
            flush.flush();
            freed_pages += 1;
            let phys = frame.start_address().as_u64();
            if run_len == 0 {
                run_start = phys;
                run_len = PAGE_SIZE;
            } else if phys == run_start + run_len as u64 {
                run_len += PAGE_SIZE;
            } else {
                release_phys_run(run_start, run_len);
                run_start = phys;
                run_len = PAGE_SIZE;
            }
        }
        Ok(())
    });

    if run_len != 0 {
        release_phys_run(run_start, run_len);
    }

    unmap_result?;

    if freed_pages != 0 {
        sub_committed_pages(freed_pages as u64);
    }
    DECOMMIT_OPS.fetch_add(1, Ordering::Relaxed);
    Ok(freed_pages)
}

/// Decommit all remaining committed pages in `res` and retire the virtual
/// address range monotonically.
pub fn release(res: VmemReservation) -> Result<usize, VmemError> {
    let freed = decommit(&res, 0, res.len)?;
    RELEASE_OPS.fetch_add(1, Ordering::Relaxed);
    Ok(freed)
}

/// Raw-pointer wrapper for C ABI `sys_vmem_reserve`.
pub fn reserve_raw(size: usize) -> Result<*mut u8, VmemError> {
    let res = reserve(size)?;
    let ptr = res.base as *mut u8;
    let mut table = RAW_RESERVATIONS.lock();
    if table.try_reserve(1).is_err() {
        drop(table);
        let _ = release(res);
        return Err(VmemError::OutOfMemory);
    }
    table.push(res);
    Ok(ptr)
}

/// Raw-pointer wrapper for C ABI `sys_vmem_commit`.
pub fn commit_raw(ptr: *mut u8, size: usize) -> Result<(), VmemError> {
    if size == 0 {
        return Ok(());
    }
    if ptr.is_null() {
        return Err(VmemError::InvalidArgs);
    }
    let aligned = align_up_page(size).ok_or(VmemError::InvalidArgs)?;
    let va = ptr as u64;
    let va_end = va.checked_add(aligned as u64).ok_or(VmemError::InvalidArgs)?;
    let table = RAW_RESERVATIONS.lock();
    let res = table
        .iter()
        .find(|r| {
            r.base
                .checked_add(r.len as u64)
                .is_some_and(|r_end| va >= r.base && va_end <= r_end)
        })
        .ok_or(VmemError::InvalidArgs)?;
    let offset = usize::try_from(va - res.base).map_err(|_| VmemError::InvalidArgs)?;
    let _ = commit(res, offset, aligned)?;
    Ok(())
}

/// Raw-pointer wrapper for C ABI `sys_vmem_decommit`.
pub fn decommit_raw(ptr: *mut u8, size: usize) -> Result<usize, VmemError> {
    if size == 0 {
        return Ok(0);
    }
    if ptr.is_null() {
        return Err(VmemError::InvalidArgs);
    }
    let aligned = align_up_page(size).ok_or(VmemError::InvalidArgs)?;
    let va = ptr as u64;
    let va_end = va.checked_add(aligned as u64).ok_or(VmemError::InvalidArgs)?;
    let table = RAW_RESERVATIONS.lock();
    let res = table
        .iter()
        .find(|r| {
            r.base
                .checked_add(r.len as u64)
                .is_some_and(|r_end| va >= r.base && va_end <= r_end)
        })
        .ok_or(VmemError::InvalidArgs)?;
    let offset = usize::try_from(va - res.base).map_err(|_| VmemError::InvalidArgs)?;
    decommit(res, offset, aligned)
}

/// Raw-pointer wrapper for C ABI `sys_vmem_release`.
pub fn release_raw(ptr: *mut u8, size: usize) -> Result<usize, VmemError> {
    if ptr.is_null() || size == 0 {
        return Ok(0);
    }
    let aligned = align_up_page(size).ok_or(VmemError::InvalidArgs)?;
    let va = ptr as u64;
    let res = {
        let mut table = RAW_RESERVATIONS.lock();
        let idx = table
            .iter()
            .position(|r| r.base == va && r.len == aligned)
            .ok_or(VmemError::InvalidArgs)?;
        table.swap_remove(idx)
    };
    release(res)
}

#[inline]
pub(crate) fn align_up_page(size: usize) -> Option<usize> {
    size.checked_add(PAGE_SIZE - 1).map(|n| n & !(PAGE_SIZE - 1))
}

pub(crate) fn validate_subrange(
    base: u64,
    res_len: usize,
    offset: usize,
    len: usize,
) -> Result<u64, VmemError> {
    if len == 0
        || !offset.is_multiple_of(PAGE_SIZE)
        || !len.is_multiple_of(PAGE_SIZE)
        || !base.is_multiple_of(PAGE_SIZE_U64)
        || base < VMEM_VIRT_BASE
    {
        return Err(VmemError::InvalidArgs);
    }
    let end_off = offset.checked_add(len).ok_or(VmemError::InvalidArgs)?;
    if end_off > res_len {
        return Err(VmemError::InvalidArgs);
    }
    let va_start = base.checked_add(offset as u64).ok_or(VmemError::InvalidArgs)?;
    let va_end = va_start.checked_add(len as u64).ok_or(VmemError::InvalidArgs)?;
    if va_end > VMEM_VIRT_LIMIT {
        return Err(VmemError::InvalidArgs);
    }
    Ok(va_start)
}

fn alloc_high_first_range(size: usize, align: usize) -> Option<u64> {
    crate::phys::alloc_phys_range(size, align, HIGH_MEM_BASE, None)
        .or_else(|| crate::phys::alloc_phys_range(size, align, MIN_LOW_PHYS, Some(HIGH_MEM_BASE)))
}

fn alloc_zeroed_high_first_frame() -> Option<u64> {
    let phys = alloc_high_first_range(PAGE_SIZE, PAGE_SIZE)?;
    zero_phys_range(phys, PAGE_SIZE);
    Some(phys)
}

fn zero_phys_range(phys: u64, len: usize) {
    let virt = crate::phys::phys_to_virt(phys as usize) as *mut u8;
    // SAFETY: `phys..phys+len` is exclusively owned PMM backing mapped by HHDM.
    unsafe { core::ptr::write_bytes(virt, 0, len) };
}

fn release_phys_run(start: u64, len: usize) {
    assert!(
        crate::phys::free_phys_range(start, len),
        "vmem: failed to free PMM region phys=0x{:X} size=0x{:X}",
        start,
        len
    );
}

fn free_phys_runs(pages: &[u64]) {
    let Some((&first, rest)) = pages.split_first() else {
        return;
    };
    let mut run_start = first;
    let mut run_len = PAGE_SIZE;
    for &phys in rest {
        if phys == run_start + run_len as u64 {
            run_len += PAGE_SIZE;
        } else {
            release_phys_run(run_start, run_len);
            run_start = phys;
            run_len = PAGE_SIZE;
        }
    }
    release_phys_run(run_start, run_len);
}

fn sub_committed_pages(delta: u64) {
    let _ = COMMITTED_PAGES.try_update(Ordering::Relaxed, Ordering::Relaxed, |cur| {
        Some(cur.saturating_sub(delta))
    });
}

struct VmemTableAllocator;

unsafe impl FrameAllocator<Size4KiB> for VmemTableAllocator {
    fn allocate_frame(&mut self) -> Option<PhysFrame<Size4KiB>> {
        let phys = alloc_zeroed_high_first_frame()?;
        Some(PhysFrame::containing_address(PhysAddr::new(phys)))
    }
}
